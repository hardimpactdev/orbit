//! The whole report path on one machine: the rendered `ExecStopPost` writes each record, the reporter script sends the
//! records with `curl` to the socket, and the agent's handler queues them. Only `systemctl` is a stub.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use orbit_proto::ScheduleRunStatus;

use super::*;
use crate::executor::schedules::spec;

const ID: &str = "123e4567-e89b-42d3-a456-426614174000";
const OTHER: &str = "223e4567-e89b-42d3-a456-426614174000";

struct Guest {
    _dir: tempfile::TempDir,
    runs: PathBuf,
    held: PathBuf,
    starts: PathBuf,
    queue: PathBuf,
    socket: PathBuf,
    path: String,
}

impl Guest {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("guest");
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let systemctl = bin.join("systemctl");
        std::fs::write(
            &systemctl,
            "#!/bin/sh\ncase \"$1\" in is-enabled) echo enabled;; is-active) echo active;; esac\n",
        )
        .unwrap();
        std::fs::set_permissions(&systemctl, std::fs::Permissions::from_mode(0o755)).unwrap();
        Self {
            runs: dir.path().join("runs"),
            held: dir.path().join("held"),
            starts: dir.path().join("starts"),
            queue: dir.path().join("queue"),
            socket: dir.path().join("reports.sock"),
            path: format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
            _dir: dir,
        }
    }

    /// The timer starts a run of Schedule `id`.
    fn timer_starts(&self, id: &str) {
        let out = Command::new("/bin/sh")
            .args(["-c", spec::START_PRE, "sh"])
            .arg(&self.starts)
            .arg(id)
            .env("TRIGGER_UNIT", "a.timer")
            .output()
            .unwrap();
        assert!(out.status.success());
    }

    /// One run of Schedule `id` ends as systemd reports it to `ExecStopPost`.
    fn run_ends(&self, id: &str, result: &str, code: &str, status: &str) {
        let out = Command::new("/bin/sh")
            .args(["-c", spec::STOP_POST, "sh", self.runs.to_str().unwrap(), id])
            .arg(&self.starts)
            .env("SERVICE_RESULT", result)
            .env("EXIT_CODE", code)
            .env("EXIT_STATUS", status)
            .output()
            .unwrap();
        assert!(out.status.success());
    }

    /// The path unit starts the reporter.
    async fn report(&self) {
        let (path, args) = (
            self.path.clone(),
            [&self.runs, &self.held, &self.socket].map(|p| p.display().to_string()),
        );
        let out = tokio::task::spawn_blocking(move || {
            Command::new("/bin/sh")
                .args(["-c", reporter::SCRIPT, "sh"])
                .args(&args)
                .arg("orbit-schedule-")
                .env("PATH", path)
                .output()
                .unwrap()
        })
        .await
        .unwrap();
        assert!(out.status.success(), "{out:?}");
    }

    /// Serves the socket as the agent does, for `caller`.
    fn serve(&self, caller: Option<Caller>) -> tokio::task::JoinHandle<()> {
        let listener = UnixListener::bind(&self.socket).unwrap();
        let queue = self.queue.clone();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let queue = queue.clone();
                serve_connection(stream, caller.clone(), move |caller, report| {
                    let queue = queue.clone();
                    async move { runs::accept_in(&queue, &caller, &report) }
                })
                .await;
            }
        })
    }

    fn names(folder: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(folder)
            .map(|entries| {
                entries
                    .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    fn queued(&self) -> Vec<orbit_proto::ScheduleRun> {
        let mut runs: Vec<_> = runs::read_queue(&self.queue)
            .unwrap()
            .into_iter()
            .map(|e| e.run)
            .collect();
        runs.sort_by(|a, b| a.schedule_id.cmp(&b.schedule_id));
        runs
    }
}

fn instance_9() -> Caller {
    Caller {
        project: "orbit-instances".into(),
        container: "instance-9".into(),
        instance_id: 9,
    }
}

/// A run that succeeds and one that fails with exit code 3 both reach the node's queue with their status and code, and
/// leave nothing behind in the container.
#[tokio::test(flavor = "multi_thread")]
async fn each_ended_run_reaches_the_queue_with_its_status_and_exit_code() {
    let guest = Guest::new();
    let agent = guest.serve(Some(instance_9()));
    guest.timer_starts(ID);
    guest.run_ends(ID, "success", "exited", "0");
    guest.run_ends(OTHER, "exit-code", "exited", "3");
    guest.report().await;
    let queued = guest.queued();
    assert_eq!(queued.len(), 2, "{queued:?}");
    assert_eq!(queued[0].schedule_id, ID);
    assert_eq!(queued[0].instance_id, Some(9));
    assert_eq!(
        queued[0].trigger,
        Some(orbit_proto::ScheduleRunTrigger::Timer)
    );
    assert!(queued[0].started_at.unwrap() <= queued[0].finished_at);
    assert_eq!(queued[0].status, ScheduleRunStatus::Success);
    assert_eq!(queued[0].exit_code, Some(0));
    assert_eq!(
        queued[0].timer_state,
        Some(orbit_proto::ScheduleTimerState::Enabled)
    );
    assert_eq!(queued[1].schedule_id, OTHER);
    assert_eq!(queued[1].status, ScheduleRunStatus::Error);
    assert_eq!(queued[1].result, "exit-code");
    assert_eq!(queued[1].exit_code, Some(3));
    assert!(Guest::names(&guest.runs).is_empty());
    assert!(Guest::names(&guest.held).is_empty());
    agent.abort();
}

/// Without the agent the records wait in the held folder, and the runs folder is empty, so the path unit does not
/// fire again. The agent's new socket starts the reporter, which then delivers them.
#[tokio::test(flavor = "multi_thread")]
async fn records_wait_in_the_held_folder_until_the_agent_serves() {
    let guest = Guest::new();
    guest.run_ends(ID, "exit-code", "exited", "1");
    guest.report().await;
    assert!(Guest::names(&guest.runs).is_empty());
    assert_eq!(Guest::names(&guest.held), [ID]);
    assert!(guest.queued().is_empty());
    // A newer run of the same Schedule replaces the held one.
    std::thread::sleep(Duration::from_millis(1100));
    guest.run_ends(ID, "success", "exited", "0");
    let agent = guest.serve(Some(instance_9()));
    guest.report().await;
    let queued = guest.queued();
    assert_eq!(queued.len(), 1, "{queued:?}");
    assert_eq!(queued[0].status, ScheduleRunStatus::Success);
    assert!(Guest::names(&guest.held).is_empty());
    agent.abort();
}

/// A caller that is no Instance container of this node is refused, and its records stay where they are.
#[tokio::test(flavor = "multi_thread")]
async fn a_caller_that_is_no_instance_container_is_refused() {
    let guest = Guest::new();
    let agent = guest.serve(None);
    guest.run_ends(ID, "success", "exited", "0");
    guest.report().await;
    assert!(guest.queued().is_empty());
    assert_eq!(Guest::names(&guest.held), [ID]);
    agent.abort();
}

/// A record the agent answers it does not hold, such as one changed after it was sent, stays.
#[tokio::test(flavor = "multi_thread")]
async fn only_the_records_the_agent_holds_leave_the_container() {
    let guest = Guest::new();
    let listener = UnixListener::bind(&guest.socket).unwrap();
    let agent = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        serve_connection(stream, Some(instance_9()), |_, _| async {
            Ok(format!("{ID} 1 success exited 0\n"))
        })
        .await;
    });
    guest.run_ends(ID, "success", "exited", "0");
    guest.report().await;
    assert_eq!(Guest::names(&guest.held), [ID]);
    agent.abort();
}

/// Over the message bus: a run stays on the node until the Hub says that it has it. What the Hub took before its answer was
/// lost comes again as the same run, so the Hub counts it once.
#[tokio::test(flavor = "multi_thread")]
async fn an_unconfirmed_run_goes_over_the_bus_again_and_counts_once() {
    use crate::test_bus::{Line, eventually};
    use orbit_bus_proto::Refusal;
    use std::collections::BTreeSet;
    use std::sync::Mutex;

    let mut line = Line::start().await;
    // What the Hub got, and what it recorded.
    let (got, recorded) = (
        Arc::new(Mutex::new(Vec::new())),
        Arc::new(Mutex::new(BTreeSet::new())),
    );
    let (all, runs) = (Arc::clone(&got), Arc::clone(&recorded));
    let answer = move |report: &[u8]| {
        let run: orbit_proto::ScheduleRun = serde_json::from_slice(report).unwrap();
        let mut all = all.lock().unwrap();
        all.push(report.to_vec());
        let reply = |ok| Ok(serde_json::to_vec(&ScheduleRunReply { ok }).unwrap());
        match all.len() {
            // It could not record this one.
            1 => return reply(false),
            2 => return Ok(b"no answer to a run".to_vec()),
            _ => {}
        }
        runs.lock()
            .unwrap()
            .insert((run.schedule_id.clone(), run.finished_at));
        // It took this one, and its answer never came.
        if all.len() == 3 {
            return Err(Refusal::new("hub.failed", "synthetic"));
        }
        reply(true)
    };
    line.answer(ask::SCHEDULE_RUN, answer).await;

    let dir = tempfile::tempdir().unwrap();
    let queue = dir.path().join("queue");
    let caller = Caller {
        project: "p".into(),
        container: "instance-7".into(),
        instance_id: 7,
    };
    let run = |id: &str| format!("{id} 1765000000 success exited 0 enabled active\n");
    let left = || runs::read_queue(&queue).unwrap().len();
    runs::accept_in(&queue, &caller, &run(ID)).unwrap();
    let (folder, queued) = (queue.clone(), Arc::new(Notify::new()));
    let held: Held = Arc::new(move || runs::read_queue(&folder));
    let delivery = tokio::spawn(deliver_held(line.uplink(), held, Arc::clone(&queued)));
    let sent = || got.lock().unwrap().len();
    for tries in 1..=3 {
        eventually("the run is sent", || sent() == tries).await;
        assert_eq!(left(), 1, "it is not confirmed");
        // The next report brings it along, before the pause is over.
        queued.notify_one();
    }
    eventually("the confirmed run is gone", || left() == 0).await;
    {
        let got = got.lock().unwrap();
        assert_eq!(got.len(), 4);
        assert!(got.iter().all(|report| *report == got[0]), "one run");
    }
    assert_eq!(recorded.lock().unwrap().len(), 1);

    // One that ends while nobody is there goes out by itself after.
    line.cut().await;
    runs::accept_in(&queue, &caller, &run(OTHER)).unwrap();
    queued.notify_one();
    line.mend().await;
    eventually("the run of the outage arrives", || left() == 0).await;
    assert_eq!(recorded.lock().unwrap().len(), 2);
    delivery.abort();
}

/// No loop on a clock reads Instance containers: a file that ticks an interval runs no command in a container. Above all none
/// whose output Incus records, as that is written under the mount point that a destroy is about to remove.
#[test]
fn no_timer_loop_execs_into_a_container() {
    fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                sources(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }
    let mut files = Vec::new();
    sources(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut files,
    );
    let execs = [
        "incus::exec",
        "exec_as(",
        "exec_in(",
        "exec_private(",
        "\"exec\"",
    ];
    // Incus records nothing of a `LocalCommand`. Whether a Process runs is known only inside its Instance: one short look a
    // minute, and never at one that sleeps.
    let look = "src/process_states.rs";
    let mut offenders = Vec::new();
    for file in &files {
        let text = std::fs::read_to_string(file).unwrap();
        // Test modules may tick for their own fakes.
        let code = text.split("#[cfg(test)]").next().unwrap_or_default();
        if code.contains("time::interval(")
            && (execs.iter().any(|exec| code.contains(exec))
                || code.contains("LocalCommand") && !file.ends_with(look))
        {
            offenders.push(file.display().to_string());
        }
    }
    assert!(offenders.is_empty(), "{offenders:?}");
    assert!(
        !files
            .iter()
            .any(|f| f.ends_with("observer/schedule_runs.rs")),
        "the periodic Schedule-run reader is back"
    );
}
