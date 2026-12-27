//! `instance.workflow_run`: one pinned external Swamp workflow, run in a restricted Instance.
//!
//! 1. The container must be a running restricted clone, by the host's own record of it.
//! 2. The host fetches the pinned commit with the order's read-only token and packs its files without Git data. The token
//!    is dropped there: no argument, file or environment of the Instance holds it.
//! 3. The archive goes to the run's private folder in the Instance and is unpacked as `agent`.
//! 4. The workflow runs as `agent` from the bundle's root, with its home and temporary folder in the run's folder. No
//!    file of the bundle runs on the host.
//! 5. The receipt is read back, what the runner left running is killed and the folder is removed. A run whose folder
//!    cannot be removed fails.
//! 6. Only then is the workspace compared with the receipt, through `orbit_git`, whose fixed settings keep the
//!    workspace's own configuration from starting a program or hiding a change.
//!
//! The journal runs the order at most once ([`crate::journal::at_most_once`]), so an interrupted run is never
//! entered again. Its folder is removed by [`sweep_left_runs`], from a record the host makes before step 3.

use std::{
    io::BufRead,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use orbit_git::{
    Answer, At, HistoryInput, HistoryQuery, NodeSystem, Worktree, WorktreeInput, archive_commit,
    history_read, worktree_exactly_clean, worktree_read,
};
use orbit_incus::{Local, LocalCommand, OutputCancel};
use orbit_proto::{
    ActionError,
    instance_workflow::{
        OUTPUT_BYTES, RECEIPT_BYTES, WorkflowOutcome, WorkflowReceipt, WorkflowReply, WorkflowRun,
        error_code, exit_allows, receipt_path, staging_dir,
    },
};
use orbit_redact::{redact_credentials, redact_tail_bytes};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::check::{REPORT_READ, RUNUSER, SYSTEM_PATH, output_tail, runtime_profile};
use super::incus::ExpandedInstance;
use super::{
    AGENT_UID, Context, Settings, WORKSPACE, container_name, credential_line, git_at, github,
    project_of,
};
use crate::executor::{cancellation, instance_lock, progress};

/// The most bytes of a packed workflow repository.
const ARCHIVE_BYTES: u64 = 64 * 1024 * 1024;
/// How much of the runner's raw output is kept to redact before the answer's tail is cut from it.
const RAW_OUTPUT_BYTES: usize = 4 * OUTPUT_BYTES;
/// The most bytes of the runner's output in a failure.
const FAILURE_OUTPUT_BYTES: usize = 2048;
/// How long each command around the runner may take.
const STEP_TIMEOUT: Duration = Duration::from_secs(120);
/// The exit status of [`FIND_RUNNER`] when there is no runner.
const NO_RUNNER: i64 = 3;
/// How often the agent looks for runs whose folder is left.
const SWEEP_INTERVAL: Duration = Duration::from_secs(30);

/// Makes the run's folder, which must not exist, for `agent` alone.
const PREPARE: &str = r#"umask 077; mkdir -- "$1"; mkdir -- "$1/bundle" "$1/state" "$1/.tmp""#;
const UNPACK: &str = r#"umask 077; tar --no-same-owner -xf "$1/bundle.tar" -C "$1/bundle"; rm -f -- "$1/bundle.tar""#;
/// `$1` is the runtime's login-shell file, which adds the managed tools and the egress proxy. The home folder is the
/// run's own, so the tools in `agent`'s home are named in full.
const TOOLS: &str = r#"
PATH="/opt/orbit-runtime/bin:/home/agent/.cargo/bin:/home/agent/.bun/bin:/home/agent/.local/bin:$PATH"
if [[ -r "$1" ]]; then . "$1"; fi
export PATH RUSTUP_HOME=/home/agent/.rustup
"#;
const FIND_RUNNER: &str = r#"
if [[ -f bin/swamp && -x bin/swamp ]]; then printf ./bin/swamp
elif type -P swamp >/dev/null; then printf swamp
else exit 3
fi
"#;
const RUN: &str = r#"exec "$2" workflow run "$3" --input "$4" --json 2>&1"#;
/// Kills every process that still has the run's environment, then removes the run's folder `$1`, and fails while either
/// is left. Runs as root, since the workflow may have left files `agent` cannot remove.
const CLEAN: &str = r#"
held() { /usr/bin/grep -slzxF -- "TMPDIR=$1/.tmp" /proc/[0-9]*/environ || :; }
for _ in 1 2 3 4 5; do
  held=$(held "$1")
  if [[ -z $held ]]; then break; fi
  for entry in $held; do
    pid=${entry#/proc/}
    kill -KILL "${pid%/environ}" 2>/dev/null || :
  done
  sleep 0.1
done
/bin/rm -rf -- "$1"
[[ -z $(held "$1") && ! -e $1 && ! -L $1 ]]
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Execution {
    Cancellable,
    /// Runs to its end after a cancellation too.
    Settling,
}

/// Runs an argv in the container: in a folder, within a time. Answers its exit status and at most the last bytes of its
/// standard output.
type Exec<'a> =
    dyn Fn(&[String], &str, Duration, usize, Execution) -> Result<(i64, Vec<u8>), ActionError> + 'a;

/// The Instance one run uses.
struct Guest<'a> {
    workspace: &'a str,
    /// The container and user Git reads as; `None` reads on this machine (tests).
    at: Option<At>,
    profile: String,
    order_id: &'a str,
    /// The run's folder ([`staging_dir`]).
    staging: String,
    unsettled: Unsettled,
    /// The container as the host's Incus holds it.
    inspect: &'a dyn Fn() -> Result<Option<ExpandedInstance>, String>,
    exec: &'a Exec<'a>,
    /// Copies a file of the host to a path in the container, for `agent` alone.
    push: &'a dyn Fn(&str, &str) -> Result<(), String>,
}

/// The runs whose folder may still be in their Instance: one file per order on the host, written before the folder is made
/// and removed once it is gone. The journal never runs an interrupted order again, so what a stopped agent left is
/// removed from here ([`sweep_left_runs`]).
struct Unsettled(PathBuf);

#[derive(Serialize, Deserialize)]
struct Left {
    instance_id: u64,
}

impl Unsettled {
    fn of(roles: &Settings) -> Self {
        Self(Path::new(&roles.state).join("workflow-runs"))
    }

    fn file(&self, order_id: &str) -> PathBuf {
        self.0.join(format!("{order_id}.json"))
    }

    fn record(&self, order_id: &str, instance_id: u64) -> std::io::Result<()> {
        let body = serde_json::to_vec(&Left { instance_id })?;
        orbit_atomic_file::publish_file(&self.file(order_id), &body, 0o600)
    }

    fn settle(&self, order_id: &str) {
        if let Err(error) = std::fs::remove_file(self.file(order_id)) {
            // The sweep finds nothing to remove and tries this again.
            tracing::warn!(%error, order = %order_id, "could not forget a cleaned workflow run");
        }
    }

    /// Each recorded order and its Instance.
    fn all(&self) -> Vec<(String, u64)> {
        let Ok(files) = std::fs::read_dir(&self.0) else {
            return Vec::new();
        };
        files
            .flatten()
            .filter_map(|file| {
                let name = file.file_name().into_string().ok()?;
                let order_id = name.strip_suffix(".json")?;
                let left: Left = serde_json::from_slice(&std::fs::read(file.path()).ok()?).ok()?;
                orbit_proto::is_order_id(order_id).then(|| (order_id.to_owned(), left.instance_id))
            })
            .collect()
    }
}

/// Kills what a run left running and removes its folder. Answers whether both are gone.
fn clean(exec: &Exec<'_>, staging: &str) -> bool {
    let argv = root_argv(CLEAN, staging);
    let ran = exec(
        &argv,
        "/",
        STEP_TIMEOUT,
        FAILURE_OUTPUT_BYTES,
        Execution::Settling,
    );
    matches!(ran, Ok((0, _)))
}

/// Refuses every container but a running restricted clone, before anything reaches it. An ordinary development guest has
/// the node's GitHub credential socket and a person's live workspace. The mark is the host's own
/// ([`github::restricted`]); nothing in the guest can set it.
fn admit(instance: Result<Option<ExpandedInstance>, String>) -> Result<(), ActionError> {
    let instance = instance
        .map_err(|_| staging_failed("Could not read the Instance's container."))?
        .ok_or_else(|| staging_failed("The Instance has no container on this node."))?;
    if !github::restricted(&instance) || instance.expanded_devices.contains_key(github::DEVICE_NAME)
    {
        return Err(ActionError::coded(
            error_code::INSTANCE_UNRESTRICTED,
            "A workflow runs only in a restricted task Instance.",
        ));
    }
    if instance.status != "Running" {
        return Err(staging_failed("The Instance's container does not run."));
    }
    Ok(())
}

/// What the runner left: its exit status, the raw end of its output and its raw receipt.
struct Ran {
    code: i32,
    output: Vec<u8>,
    receipt: Option<Vec<u8>>,
}

fn staging_failed(what: &str) -> ActionError {
    ActionError::coded(error_code::STAGING_FAILED, what)
}

/// A cancellation stays one; any other failure to run a command takes `code`.
fn recoded(error: ActionError, code: &str, what: &str) -> ActionError {
    if error.code() == orbit_proto::rpc::CANCELLED {
        error
    } else {
        ActionError::coded(code, format_args!("{what} ({})", error.code()))
    }
}

impl Guest<'_> {
    /// `runuser` into `agent` with its groups and a fresh environment, whose home and temporary folder are the run's.
    fn agent_argv(&self, script: &str, args: &[&str]) -> Vec<String> {
        let home = format!("{}/.tmp", self.staging);
        let mut argv: Vec<String> = [RUNUSER, "-u", "agent", "--", "/usr/bin/env", "-i"]
            .map(str::to_owned)
            .into();
        argv.extend([
            format!("HOME={home}"),
            format!("TMPDIR={home}"),
            "USER=agent".into(),
            "LOGNAME=agent".into(),
            format!("PATH={SYSTEM_PATH}"),
        ]);
        argv.extend(["/bin/bash", "-ec", script, "orbit-workflow"].map(str::to_owned));
        argv.extend(args.iter().map(|arg| (*arg).to_owned()));
        argv
    }

    fn step(&self, script: &str, what: &str) -> Result<(), ActionError> {
        let argv = self.agent_argv(script, &[&self.staging]);
        let ran = (self.exec)(
            &argv,
            "/",
            STEP_TIMEOUT,
            FAILURE_OUTPUT_BYTES,
            Execution::Cancellable,
        )
        .map_err(|error| recoded(error, error_code::STAGING_FAILED, what))?;
        if ran.0 == 0 {
            Ok(())
        } else {
            Err(staging_failed(what))
        }
    }

    /// Runs the workflow from the host file `fetch` answers, and answers its verified, redacted receipt.
    fn run(
        &self,
        order: &WorkflowRun,
        fetch: impl FnOnce() -> Result<String, ActionError>,
    ) -> Result<WorkflowReply, ActionError> {
        admit((self.inspect)())?;
        let archive = fetch()?;
        self.unsettled
            .record(self.order_id, order.instance_id)
            .map_err(|_| staging_failed("Could not record the run on the host."))?;
        let ran = self.place(&archive).and_then(|()| self.execute(order));
        // The folder is gone and the runner's processes are dead before the workspace is judged. One more try covers an
        // Incus that was briefly away; after that the record stays for the sweep, and the run never counts as clean.
        if (0..2).any(|_| clean(self.exec, &self.staging)) {
            self.unsettled.settle(self.order_id);
        } else {
            let left = "The run's folder could not be removed from the Instance yet.";
            tracing::warn!(folder = %self.staging, "could not remove a workflow run's folder in the Instance");
            return Err(match ran {
                Ok(_) => ActionError::coded(error_code::CLEANUP_FAILED, left),
                Err(error) => error.map_message(|message| format!("{message} {left}")),
            });
        }
        let ran = ran?;
        let output_tail = redact_tail_bytes(&String::from_utf8_lossy(&ran.output), OUTPUT_BYTES);
        let receipt = accepted(order, &ran, &output_tail)?;
        self.verify(order, &receipt)?;
        Ok(WorkflowReply {
            receipt: receipt.redacted(redact_credentials),
            output_tail,
            process_exit_code: ran.code,
        })
    }

    fn place(&self, archive: &str) -> Result<(), ActionError> {
        self.step(PREPARE, "Could not make the run's folder in the Instance.")?;
        (self.push)(archive, &format!("{}/bundle.tar", self.staging))
            .map_err(|_| staging_failed("Could not copy the workflow bundle into the Instance."))?;
        self.step(
            UNPACK,
            "Could not unpack the workflow bundle in the Instance.",
        )
    }

    fn execute(&self, order: &WorkflowRun) -> Result<Ran, ActionError> {
        let bundle = format!("{}/bundle", self.staging);
        let find = self.agent_argv(&format!("{TOOLS}{FIND_RUNNER}"), &[&self.profile]);
        let missing = "Could not look for the workflow runner.";
        let runner = match (self.exec)(
            &find,
            &bundle,
            STEP_TIMEOUT,
            FAILURE_OUTPUT_BYTES,
            Execution::Cancellable,
        )
        .map_err(|error| recoded(error, error_code::RUNNER_FAILED, missing))?
        {
            (0, found) if found == b"./bin/swamp" => "./bin/swamp",
            (0, found) if found == b"swamp" => "swamp",
            (NO_RUNNER, _) => {
                return Err(ActionError::coded(
                    error_code::RUNNER_MISSING,
                    "The workflow bundle has no executable bin/swamp and the Instance has no swamp.",
                ));
            }
            _ => return Err(ActionError::coded(error_code::RUNNER_FAILED, missing)),
        };
        let input = order.runner_input(&self.staging);
        let argv = self.agent_argv(
            &format!("{TOOLS}{RUN}"),
            &[&self.profile, runner, &order.workflow, &input],
        );
        let (code, output) = (self.exec)(
            &argv,
            &bundle,
            Duration::from_secs(order.timeout_seconds),
            RAW_OUTPUT_BYTES,
            Execution::Cancellable,
        )
        .map_err(|error| {
            if error.code() == "incus.operation_timeout" {
                ActionError::coded(
                    error_code::TIMED_OUT,
                    format_args!(
                        "The workflow did not finish within {}s.",
                        order.timeout_seconds
                    ),
                )
            } else {
                recoded(
                    error,
                    error_code::RUNNER_FAILED,
                    "Could not run the workflow in the Instance.",
                )
            }
        })?;
        Ok(Ran {
            // An exit status is 0 to 255; anything else is a failure all the same.
            code: i32::try_from(code).unwrap_or(-1),
            output,
            receipt: self.receipt(),
        })
    }

    /// The raw receipt, one byte past its limit when it is too large. `None` when there is no plain file of `agent`'s.
    fn receipt(&self) -> Option<Vec<u8>> {
        let limit = RECEIPT_BYTES + 1;
        let argv = self.agent_argv(
            REPORT_READ,
            &[&receipt_path(&self.staging), &limit.to_string()],
        );
        match (self.exec)(&argv, "/", STEP_TIMEOUT, limit, Execution::Settling) {
            Ok((0, raw)) if !raw.is_empty() => Some(raw),
            _ => None,
        }
    }

    /// Compares the workspace with what the receipt says of it.
    fn verify(&self, order: &WorkflowRun, receipt: &WorkflowReceipt) -> Result<(), ActionError> {
        let wrong = |what: &str| ActionError::coded(error_code::INVALID_WORKSPACE_STATE, what);
        // Its workspace is neither published nor repaired.
        if receipt.outcome == WorkflowOutcome::UpgradeFailed {
            return Ok(());
        }
        let unreadable = |failure: orbit_git::Failure| {
            wrong(&format!("Could not read the workspace ({}).", failure.code))
        };
        let input =
            WorktreeInput::verification(self.workspace, self.at.clone()).map_err(unreadable)?;
        let Worktree::Present {
            head,
            branch,
            modified,
            untracked,
            ..
        } = worktree_read(&NodeSystem::new(), &input).map_err(unreadable)?
        else {
            return Err(wrong("The workspace has no checkout."));
        };
        // The count names an ordinary change; the second read also finds one the workflow hid from it.
        let clean = modified.count + untracked.count == 0
            && worktree_exactly_clean(&NodeSystem::new(), self.workspace, self.at.as_ref())
                .map_err(unreadable)?;
        if !clean {
            return Err(wrong(
                "The workspace has uncommitted, untracked or hidden changes.",
            ));
        }
        let base = order.expected_base_commit.as_str();
        let expected = receipt.head_commit.as_deref().unwrap_or(base);
        if head.as_deref() != Some(expected) {
            return Err(wrong(
                "The workspace is not at the commit the receipt names.",
            ));
        }
        if !receipt.outcome.has_commit() {
            return Ok(());
        }
        if branch.as_deref() != Some(order.branch.as_str()) {
            return Err(wrong("The workspace is not on the Instance's branch."));
        }
        if expected == base {
            return Err(wrong("The receipt's commit is the base commit."));
        }
        let query = HistoryQuery::IsAncestor([base.to_owned(), expected.to_owned()]);
        let descends = HistoryInput::new(self.workspace, vec![query])
            .and_then(|input| history_read(&NodeSystem::new(), &input.at(self.at.clone())));
        match descends {
            Ok(history) if history.answers == [Answer::Bool(true)] => Ok(()),
            Err(failure) if failure.code != "git.commit_missing" => Err(unreadable(failure)),
            _ => Err(wrong(
                "The receipt's commit does not descend from the base commit.",
            )),
        }
    }
}

/// `script` as root in an environment of its own, so it never takes its own shell for one the runner left.
fn root_argv(script: &str, staging: &str) -> Vec<String> {
    let path = format!("PATH={SYSTEM_PATH}");
    [
        "/usr/bin/env",
        "-i",
        &path,
        "/bin/bash",
        "-ec",
        script,
        "orbit-workflow",
        staging,
    ]
    .map(str::to_owned)
    .into()
}

/// The runner's receipt when it is one for this order and its exit status allows the outcome.
fn accepted(order: &WorkflowRun, ran: &Ran, tail: &str) -> Result<WorkflowReceipt, ActionError> {
    let receipt = ran
        .receipt
        .as_deref()
        .ok_or("The workflow left no receipt.")
        .and_then(WorkflowReceipt::parse)
        .and_then(|receipt| {
            receipt.answers(&order.request_id, &order.expected_base_commit)?;
            Ok(receipt)
        });
    match receipt {
        Ok(receipt) => {
            exit_allows(receipt.outcome, ran.code)?;
            Ok(receipt)
        }
        Err(what) if ran.code == 0 => Err(ActionError::coded(error_code::INVALID_RECEIPT, what)),
        Err(what) => Err(ActionError::coded(
            error_code::RUNNER_FAILED,
            format_args!(
                "The runner exited with {}. {what}\n{}",
                ran.code,
                redact_tail_bytes(tail, FAILURE_OUTPUT_BYTES)
            ),
        )),
    }
}

/// Packs the pinned commit into `folder` on the host. The token is zeroized when this ends.
fn fetch_source(
    order: &WorkflowRun,
    token: Zeroizing<String>,
    folder: &Path,
) -> Result<String, ActionError> {
    let unavailable = |what: String| ActionError::coded(error_code::SOURCE_UNAVAILABLE, what);
    let url = order.source_url();
    let line = Zeroizing::new(credential_line(&url, &token).map_err(unavailable)?);
    let folder = folder
        .to_str()
        .ok_or_else(|| unavailable("The host's temporary folder is not UTF-8.".into()))?;
    let archive = archive_commit(
        &NodeSystem::new(),
        &url,
        Some(line.as_bytes()),
        &order.source_commit,
        folder,
    )
    .map_err(|failure| unavailable(failure.to_string()))?;
    let size = std::fs::metadata(&archive)
        .map_err(|error| unavailable(format!("Could not read the packed workflow: {error}")))?
        .len();
    if size > ARCHIVE_BYTES {
        return Err(unavailable(format!(
            "The workflow repository is larger than {ARCHIVE_BYTES} bytes."
        )));
    }
    Ok(archive.display().to_string())
}

/// Carries out one checked order. The caller holds the Instance.
pub(in crate::executor) fn run(
    ctx: &Context,
    mut order: WorkflowRun,
) -> Result<Value, ActionError> {
    cancellation::checkpoint()?;
    let project = project_of(&ctx.roles, order.instance_id)?;
    let name = container_name(order.instance_id);
    // Outside the order loop there is no order id; the folder then only needs a name of its own.
    let order_id = progress::order().unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let signal = cancellation::signal().unwrap_or_default();
    let exec = |argv: &[String], cwd: &str, timeout: Duration, limit: usize, execution| {
        exec_in(
            &project, &name, &signal, argv, cwd, timeout, limit, execution,
        )
    };
    let push = |source: &str, target: &str| {
        super::incus::push_node_file(
            &project,
            &name,
            source,
            target,
            (AGENT_UID, AGENT_UID, "0600"),
        )
    };
    let inspect = || super::incus::read(&project, &name);
    let guest = Guest {
        workspace: WORKSPACE,
        at: Some(git_at(&project, &name)?),
        profile: runtime_profile(&ctx.roles.prefix),
        staging: staging_dir(&order_id),
        order_id: &order_id,
        unsettled: Unsettled::of(&ctx.roles),
        inspect: &inspect,
        exec: &exec,
        push: &push,
    };
    let folder = source_folder(&ctx.roles.state)
        .map_err(|_| staging_failed("Could not make a temporary folder on the host."))?;
    let token = std::mem::take(&mut order.source_token);
    let fetch = || {
        let archive = fetch_source(&order, token, folder.path())?;
        cancellation::checkpoint()?;
        Ok(archive)
    };
    guest.run(&order, fetch).map(|reply| json!(reply))
}

/// Where the host packs the workflow repositories it fetched.
fn sources(state: &str) -> PathBuf {
    Path::new(state).join("workflow-sources")
}

/// A private folder for one run's fetch, removed when dropped.
fn source_folder(state: &str) -> std::io::Result<tempfile::TempDir> {
    use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
    // `tempfile` alone leaves a folder's mode to the umask, and other host users could read the repository.
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(sources(state))?;
    tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(sources(state))
}

/// Removes what a stopped agent left of its fetches. Only for the agent's start, when no order runs yet.
pub(crate) fn sweep_workflow_sources(state: &str) {
    match std::fs::remove_dir_all(sources(state)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            tracing::warn!(%error, "could not remove the workflow sources of the last run");
        }
        _ => {}
    }
}

/// Runs an argv as root in the container ([`Exec`]).
#[expect(
    clippy::too_many_arguments,
    reason = "The container and signal are bound once by each caller"
)]
fn exec_in(
    project: &str,
    name: &str,
    signal: &OutputCancel,
    argv: &[String],
    cwd: &str,
    timeout: Duration,
    limit: usize,
    execution: Execution,
) -> Result<(i64, Vec<u8>), ActionError> {
    let cmd = LocalCommand {
        argv,
        uid: 0,
        gid: 0,
        cwd,
        stdin: None,
        max_output: limit,
    };
    let local = Local::default();
    let deadline = Instant::now() + timeout;
    let read = move |reader: &mut dyn BufRead| output_tail(reader, limit);
    let result = match execution {
        Execution::Cancellable => {
            let result =
                local.exec_read_stdout_cancellable(project, name, &cmd, deadline, signal, read);
            cancellation::checkpoint()?;
            result
        }
        Execution::Settling => local.exec_read_stdout(project, name, &cmd, deadline, read),
    };
    result
        .map(|ran| (ran.code, ran.stdout))
        .map_err(|error| ActionError::coded(error.code, "Could not run in the Instance."))
}

/// Removes the folder of every run that ended without removing its own: at start, when no order runs yet, and then as
/// soon as the Instance can be reached. It never enters the workflow or touches the journal.
pub(crate) async fn sweep_left_runs(ctx: Arc<Context>) {
    loop {
        let ctx = Arc::clone(&ctx);
        let _ = tokio::task::spawn_blocking(move || {
            let container = |id: u64| {
                let project = project_of(&ctx.roles, id)?;
                Ok::<_, String>((project, container_name(id)))
            };
            sweep(
                &Unsettled::of(&ctx.roles),
                &|id| {
                    let (project, name) = container(id)?;
                    Ok(super::incus::instance(&project, &name)?.map(|held| held.status))
                },
                &|id, staging| {
                    let Ok((project, name)) = container(id) else {
                        return false;
                    };
                    let signal = OutputCancel::default();
                    let exec = |argv: &[String], cwd: &str, timeout, limit, execution| {
                        exec_in(
                            &project, &name, &signal, argv, cwd, timeout, limit, execution,
                        )
                    };
                    clean(&exec, staging)
                },
            );
        })
        .await;
        tokio::time::sleep(SWEEP_INTERVAL).await;
    }
}

/// One pass over the recorded runs. `status` answers the container's status, `None` when it is gone, and `clean` removes
/// a run's folder from it. A record stays until its folder or its container is gone.
fn sweep(
    unsettled: &Unsettled,
    status: &dyn Fn(u64) -> Result<Option<String>, String>,
    clean: &dyn Fn(u64, &str) -> bool,
) {
    for (order_id, instance_id) in unsettled.all() {
        // A run holds its Instance from before its record until after its own cleanup, so this never meets a live one.
        let Some(_instance) = instance_lock::try_hold_preserving_activity(instance_id) else {
            continue;
        };
        let settled = match status(instance_id) {
            Ok(None) => true,
            Ok(Some(status)) if status == "Running" => clean(instance_id, &staging_dir(&order_id)),
            _ => false,
        };
        if settled {
            unsettled.settle(&order_id);
            tracing::info!(order = %order_id, instance = instance_id, "removed the folder of an ended workflow run");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::{Cell, RefCell},
        process::{Command, Stdio},
    };

    use super::*;

    const TOKEN: &str = "ghs_syntheticWorkflowToken0123456789";
    const LEAK: &str = "ghp_syntheticLeakedByWorkflow0123456789";

    fn git(folder: &Path, args: &[&str]) -> String {
        let done = Command::new("/usr/bin/git")
            .args(["-c", "user.name=Orbit", "-c", "user.email=test@orbit.test"])
            .args(args)
            .current_dir(folder)
            .output()
            .unwrap();
        assert!(
            done.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&done.stderr)
        );
        String::from_utf8(done.stdout).unwrap().trim().to_owned()
    }

    /// A workspace on branch `task` at its base commit, and a run in it.
    struct Case {
        root: tempfile::TempDir,
        base: String,
        staging: String,
        /// Every argv the run used, joined.
        seen: RefCell<Vec<String>>,
        /// Fails the runner's own exec with this error after it ran.
        fail_run: Option<ActionError>,
        /// Stops the agent, as a panic does, once the runner ended.
        stop: bool,
        /// How many cleanups fail before one runs.
        fail_clean: Cell<usize>,
        /// The container's own configuration and devices.
        container: (Value, Value),
        order_id: String,
        instance_id: u64,
        fetched: Cell<bool>,
    }

    impl Case {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let workspace = root.path().join("workspace");
            std::fs::create_dir(&workspace).unwrap();
            git(&workspace, &["init", "-q", "-b", "task"]);
            std::fs::write(workspace.join("lock"), "one").unwrap();
            git(&workspace, &["add", "lock"]);
            git(&workspace, &["commit", "-qm", "base"]);
            let order_id = format!("test-{}", uuid::Uuid::new_v4());
            Self {
                base: git(&workspace, &["rev-parse", "HEAD"]),
                staging: staging_dir(&order_id),
                order_id,
                // The locks are the whole test process's.
                instance_id: u64::from(uuid::Uuid::new_v4().as_fields().0) + (1 << 33),
                root,
                seen: RefCell::default(),
                fail_run: None,
                stop: false,
                fail_clean: Cell::new(0),
                container: (json!({github::RESTRICTED: "true"}), json!({})),
                fetched: Cell::new(false),
            }
        }

        fn workspace(&self) -> PathBuf {
            self.root.path().join("workspace")
        }

        fn order(&self) -> WorkflowRun {
            WorkflowRun::parse(&json!({
                "instance_id": self.instance_id, "request_id": "run-1", "branch": "task",
                "expected_base_commit": self.base, "source_repo": "example/maintenance",
                "source_commit": "a".repeat(40), "source_token": TOKEN, "workflow": "upgrade",
                "context": {
                    "project_id": 3, "project_slug": "shop", "repo": "example/shop",
                    "default_branch": "main", "orbit_run_id": 42, "orbit_schedule_id": 5,
                    "idempotency_key": "nightly",
                },
                "inputs": {"note": "it's \"quoted\" $HOME"},
                "timeout_seconds": 60,
            }))
            .unwrap()
        }

        /// A receipt for `outcome`; `HEAD` stands for the workspace's commit when the runner writes it.
        fn receipt(&self, outcome: &str) -> Value {
            let commit = matches!(outcome, "ready_for_pr" | "tests_failed");
            json!({
                "schema_version": 1, "request_id": "run-1", "outcome": outcome,
                "base_commit": self.base, "head_commit": commit.then_some("HEAD"),
                "changed_files": ["lock"], "ecosystems": ["composer"],
                "package_summary": format!("upgraded with {LEAK}"),
                "patch_sha256": commit.then(|| "b".repeat(64)), "patch_bytes": 10,
                "failed_command": null, "exit_code": null,
                "sanitized_summary": format!("TOKEN={LEAK}"),
                "evidence_excerpt": null, "evidence_truncated": false,
                "pr_title": commit.then_some("Upgrade"), "pr_body": commit.then_some("Body"),
            })
        }

        /// A `bin/swamp` that runs `body` in the workspace, then writes `receipt` when there is one, and exits `code`.
        fn runner(&self, body: &str, receipt: Option<&Value>, code: i32) -> String {
            let write = receipt.map_or_else(String::new, |receipt| {
                format!(
                    "receipt=$(cat <<'JSON'\n{receipt}\nJSON\n)\n\
                     printf '%s' \"${{receipt//\\\"HEAD\\\"/\\\"$(git rev-parse HEAD)\\\"}}\" > \"$bundle/../receipt.json\"\n"
                )
            });
            format!(
                "#!/bin/bash\nset -e\nbundle=$PWD\nprintf '%s\\n' \"$@\" > '{args}'\nenv > '{env}'\n\
                 commit() {{ echo two > lock; git -c user.name=W -c user.email=w@orbit.test commit -qam up; }}\n\
                 cd '{workspace}'\necho working; echo 'TOKEN={LEAK}' >&2\n{body}\n{write}exit {code}\n",
                args = self.root.path().join("args").display(),
                env = self.root.path().join("env").display(),
                workspace = self.workspace().display(),
            )
        }

        fn unsettled(&self) -> Unsettled {
            Unsettled(self.root.path().join("workflow-runs"))
        }

        fn left(&self) -> bool {
            Path::new(&self.staging).symlink_metadata().is_ok()
        }

        /// Runs an argv as the container would, without `runuser`.
        fn exec(
            &self,
            argv: &[String],
            cwd: &str,
            limit: usize,
        ) -> Result<(i64, Vec<u8>), ActionError> {
            self.seen.borrow_mut().push(argv.join(" "));
            if argv.iter().any(|arg| arg == CLEAN) && self.fail_clean.get() > 0 {
                self.fail_clean.set(self.fail_clean.get() - 1);
                return Err(ActionError::coded("incus.api_failed", "gone"));
            }
            let argv = if argv[0] == RUNUSER { &argv[4..] } else { argv };
            let done = Command::new(&argv[0])
                .args(&argv[1..])
                .current_dir(cwd)
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .unwrap();
            if argv.iter().any(|arg| arg.ends_with(RUN)) {
                assert!(!self.stop, "the agent stops");
                if let Some(error) = &self.fail_run {
                    return Err(error.clone());
                }
            }
            let kept = output_tail(&mut std::io::Cursor::new(done.stdout), limit).unwrap();
            Ok((i64::from(done.status.code().unwrap_or(-1)), kept))
        }

        /// How often the workflow itself ran.
        fn runs(&self) -> usize {
            let seen = self.seen.borrow();
            seen.iter().filter(|argv| argv.contains(RUN)).count()
        }

        /// Runs the workflow whose bundle holds `runner` as its executable `bin/swamp`, and checks that its folder goes.
        fn run(&self, runner: Option<&str>) -> Result<WorkflowReply, ActionError> {
            let result = self.attempt(runner);
            assert!(!self.left(), "the run's folder is left: {result:?}");
            assert!(self.unsettled().all().is_empty());
            result
        }

        fn attempt(&self, runner: Option<&str>) -> Result<WorkflowReply, ActionError> {
            let bundle = self.root.path().join("source");
            std::fs::create_dir_all(bundle.join("bin")).unwrap();
            if let Some(runner) = runner {
                std::fs::write(bundle.join("bin/swamp"), runner).unwrap();
                std::fs::set_permissions(
                    bundle.join("bin/swamp"),
                    std::os::unix::fs::PermissionsExt::from_mode(0o755),
                )
                .unwrap();
            }
            let archive = self.root.path().join("source.tar");
            let packed = Command::new("tar")
                .args(["-cf", archive.to_str().unwrap(), "-C"])
                .arg(&bundle)
                .arg(".")
                .status()
                .unwrap();
            assert!(packed.success());

            let exec = |argv: &[String], cwd: &str, _: Duration, limit: usize, _: Execution| {
                self.exec(argv, cwd, limit)
            };
            let inspect = || {
                Ok(Some(ExpandedInstance {
                    status: "Running".into(),
                    config: serde_json::from_value(self.container.0.clone()).unwrap(),
                    expanded_devices: serde_json::from_value(self.container.1.clone()).unwrap(),
                }))
            };
            let push = |source: &str, target: &str| {
                std::fs::copy(source, target)
                    .map(drop)
                    .map_err(|error| error.to_string())
            };
            let workspace = self.workspace();
            let guest = Guest {
                workspace: workspace.to_str().unwrap(),
                at: None,
                profile: "/nonexistent/runtime.sh".into(),
                staging: self.staging.clone(),
                order_id: &self.order_id,
                unsettled: self.unsettled(),
                inspect: &inspect,
                exec: &exec,
                push: &push,
            };
            guest.run(&self.order(), || {
                self.fetched.set(true);
                Ok(archive.to_str().unwrap().to_owned())
            })
        }

        /// One sweep that finds the container in `status`.
        fn sweep(&self, status: &Result<Option<String>, String>) {
            sweep(&self.unsettled(), &|_| status.clone(), &|id, staging| {
                assert_eq!(id, self.instance_id);
                let exec = |argv: &[String], cwd: &str, _: Duration, limit: usize, _: Execution| {
                    self.exec(argv, cwd, limit)
                };
                clean(&exec, staging)
            });
        }

        fn code(&self, runner: &str) -> String {
            let error = self.run(Some(runner)).expect_err("a refusal");
            assert!(!error.message().contains(LEAK), "{error}");
            error.code().to_owned()
        }
    }

    #[test]
    fn a_ready_receipt_runs_from_the_bundle_root_with_the_merged_input_and_no_token() {
        let case = Case::new();
        let receipt = case.receipt("ready_for_pr");
        let reply = case
            .run(Some(&case.runner("commit", Some(&receipt), 0)))
            .unwrap();
        assert_eq!(reply.process_exit_code, 0);
        assert_eq!(reply.output_tail, "working\nTOKEN=[REDACTED]");
        let head = git(&case.workspace(), &["rev-parse", "HEAD"]);
        assert_eq!(reply.receipt.head_commit, Some(head));
        assert_eq!(reply.receipt.patch_sha256, Some("b".repeat(64)));
        assert_eq!(reply.receipt.sanitized_summary, "TOKEN=[REDACTED]");
        assert_eq!(
            reply.receipt.package_summary.as_deref(),
            Some("upgraded with [REDACTED]")
        );

        let read = |name| std::fs::read_to_string(case.root.path().join(name)).unwrap();
        let args = read("args");
        let args: Vec<&str> = args.lines().collect();
        assert_eq!(args[..4], ["workflow", "run", "upgrade", "--input"]);
        assert_eq!(args[5..], ["--json"]);
        let staging = &case.staging;
        assert_eq!(
            serde_json::from_str::<Value>(args[4]).unwrap(),
            json!({
                "note": "it's \"quoted\" $HOME", "request_id": "run-1", "orbit_run_id": 42,
                "orbit_schedule_id": 5, "project_id": 3, "project_slug": "shop",
                "repo": "example/shop", "default_branch": "main", "workspace_path": "/srv/workspace",
                "expected_base_commit": case.base, "idempotency_key": "nightly",
                "receipt_path": format!("{staging}/receipt.json"),
                "state_dir": format!("{staging}/state"),
            })
        );
        let env = read("env");
        let has = |line: String| env.lines().any(|held| held == line);
        assert!(has(format!("HOME={staging}/.tmp")) && has(format!("TMPDIR={staging}/.tmp")));
        assert!(has(format!("PWD={staging}/bundle")), "{env}");
        assert!(!env.contains(TOKEN));
        for argv in case.seen.borrow().iter() {
            assert!(!argv.contains(TOKEN), "{argv}");
            assert!(
                argv.starts_with("/usr/sbin/runuser -u agent -- /usr/bin/env -i ")
                    || argv.contains(CLEAN),
                "{argv}"
            );
        }
    }

    #[test]
    fn the_exit_status_decides_which_outcomes_are_accepted() {
        for (outcome, body, code, refused) in [
            ("ready_for_pr", "commit", 1, true),
            ("noop", "", 0, false),
            ("noop", "", 1, true),
            ("ineligible", "", 0, false),
            ("ineligible", "", 2, true),
            ("tests_failed", "commit", 0, false),
            ("tests_failed", "commit", 7, false),
            ("upgrade_failed", "touch left", 0, false),
            ("upgrade_failed", "touch left", 7, false),
        ] {
            let case = Case::new();
            let runner = case.runner(body, Some(&case.receipt(outcome)), code);
            match case.run(Some(&runner)) {
                Ok(reply) => {
                    assert!(!refused, "{outcome} with {code}");
                    assert_eq!(reply.process_exit_code, code);
                }
                Err(error) => {
                    assert!(refused, "{outcome} with {code}: {error}");
                    assert_eq!(error.code(), error_code::INVALID_RECEIPT_EXIT_CODE);
                }
            }
        }
    }

    #[test]
    fn an_ordinary_development_guest_is_refused_before_anything_happens() {
        let socket = json!({github::DEVICE_NAME: {"type": "disk"}});
        for (config, devices) in [
            (json!({}), socket.clone()),
            (json!({}), json!({})),
            (json!({github::RESTRICTED: "false"}), json!({})),
            // A mark does not outweigh a credential socket that is there.
            (json!({github::RESTRICTED: "true"}), socket),
        ] {
            let mut case = Case::new();
            case.container = (config, devices);
            let runner = case.runner("commit", Some(&case.receipt("ready_for_pr")), 0);
            assert_eq!(case.code(&runner), error_code::INSTANCE_UNRESTRICTED);
            assert!(!case.fetched.get() && case.seen.borrow().is_empty());
            assert_eq!(git(&case.workspace(), &["rev-parse", "HEAD"]), case.base);

            case.container = (json!({github::RESTRICTED: "true"}), json!({}));
            assert!(case.run(Some(&runner)).is_ok());
        }
        let stopped = ExpandedInstance {
            status: "Stopped".into(),
            config: [(github::RESTRICTED.into(), "true".into())].into(),
            ..ExpandedInstance::default()
        };
        for held in [Ok(Some(stopped)), Ok(None), Err("away".into())] {
            assert_eq!(admit(held).unwrap_err().code(), error_code::STAGING_FAILED);
        }
    }

    #[test]
    fn a_receipt_that_leaves_a_field_out_never_counts() {
        for outcome in ["ready_for_pr", "tests_failed"] {
            let case = Case::new();
            let full = case.receipt(outcome);
            let mut short = full.clone();
            for name in ["failed_command", "exit_code", "evidence_excerpt"] {
                short.as_object_mut().unwrap().remove(name);
            }
            let positional: Value = full.as_object().unwrap().values().cloned().collect();
            for receipt in [short, positional] {
                for (code, refusal) in [
                    (0, error_code::INVALID_RECEIPT),
                    (1, error_code::RUNNER_FAILED),
                ] {
                    assert_eq!(case.code(&case.runner("", Some(&receipt), code)), refusal);
                }
            }
        }
    }

    /// The agent stops in the middle of a run. The journal answers the order as interrupted; the folder goes once the
    /// Instance can be reached, and nothing runs the workflow again.
    #[test]
    fn the_folder_of_an_interrupted_run_goes_after_the_restart() {
        use crate::journal::{Journal, Recall};
        use orbit_proto::action::INSTANCE_WORKFLOW_RUN;

        let mut case = Case::new();
        case.stop = true;
        let journal = Journal::open(&case.root.path().join("journal")).unwrap();
        journal
            .start(&case.order_id, INSTANCE_WORKFLOW_RUN)
            .unwrap();
        let runner = case.runner("setsid sleep 300 >/dev/null 2>&1 &", None, 0);
        let stopped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _instance = instance_lock::hold(case.instance_id);
            let _ = case.attempt(Some(&runner));
        }));
        assert!(stopped.is_err() && case.left());

        let recall = || {
            journal
                .recall(&case.order_id, INSTANCE_WORKFLOW_RUN)
                .unwrap()
        };
        let Recall::Answer(answer) = recall() else {
            panic!("the interrupted run may start again");
        };
        assert_eq!(answer.error_code.as_deref(), Some("operation.interrupted"));

        let running = Ok(Some("Running".to_owned()));
        for unreachable in [Err("away".into()), Ok(Some("Stopped".to_owned()))] {
            case.sweep(&unreachable);
            assert!(case.left() && case.unsettled().all().len() == 1);
        }
        {
            let _instance = instance_lock::hold(case.instance_id);
            case.sweep(&running);
            assert!(case.left(), "a sweep met a held Instance");
        }
        case.fail_clean.set(1);
        case.sweep(&running);
        assert!(case.left() && case.unsettled().all().len() == 1);
        case.sweep(&running);
        assert!(!case.left() && case.unsettled().all().is_empty());
        assert_eq!(case.runs(), 1);
        assert_eq!(recall(), Recall::Answer(answer));
    }

    #[test]
    fn a_fetch_the_agent_stopped_in_is_removed_at_its_start() {
        let state = tempfile::tempdir().unwrap();
        let path = state.path().to_str().unwrap();
        sweep_workflow_sources(path);
        let left = source_folder(path).unwrap().keep();
        std::fs::write(left.join("source.tar"), "private").unwrap();
        sweep_workflow_sources(path);
        assert!(!left.exists());
        let folder = source_folder(path).unwrap();
        let mode = std::os::unix::fs::PermissionsExt::mode(
            &folder.path().metadata().unwrap().permissions(),
        );
        assert_eq!(mode & 0o777, 0o700);
    }

    #[test]
    fn a_run_whose_folder_stays_fails_and_is_swept_later() {
        for (fail_run, code) in [
            (None, error_code::CLEANUP_FAILED),
            (
                Some(orbit_proto::rpc::cancelled()),
                orbit_proto::rpc::CANCELLED,
            ),
        ] {
            let mut case = Case::new();
            case.fail_run = fail_run;
            let runner = case.runner("commit", Some(&case.receipt("ready_for_pr")), 0);
            case.fail_clean.set(2);
            let error = case.attempt(Some(&runner)).expect_err("a folder is left");
            assert_eq!(error.code(), code);
            assert!(error.message().contains("could not be removed"), "{error}");
            assert!(case.left() && case.unsettled().all().len() == 1);
            case.sweep(&Ok(Some("Running".into())));
            assert!(!case.left() && case.unsettled().all().is_empty());
        }
        // One failure is retried at once, and a container that is gone took its folder along.
        let case = Case::new();
        case.fail_clean.set(1);
        assert!(
            case.run(Some(&case.runner("", Some(&case.receipt("noop")), 0)))
                .is_ok()
        );
        case.unsettled()
            .record(&case.order_id, case.instance_id)
            .unwrap();
        case.sweep(&Ok(None));
        assert!(case.unsettled().all().is_empty());
    }

    #[test]
    fn a_missing_foreign_or_unsafe_receipt_is_refused() {
        let case = Case::new();
        let error = case
            .run(Some(&case.runner("", None, 9)))
            .expect_err("no receipt");
        assert_eq!(error.code(), error_code::RUNNER_FAILED);
        assert!(
            error.message().contains("exited with 9") && error.message().contains("[REDACTED]"),
            "{error}"
        );
        assert!(!error.message().contains(LEAK), "{error}");

        let mut foreign = case.receipt("noop");
        foreign["request_id"] = json!("run-2");
        let mut other_base = case.receipt("noop");
        other_base["base_commit"] = json!("c".repeat(40));
        let mut version = case.receipt("noop");
        version["schema_version"] = json!(2);
        let link = "printf '{}' > ../kept; ln -s \"$PWD/../kept\" \"$bundle/../receipt.json\"";
        let large = "head -c 70000 /dev/zero > \"$bundle/../receipt.json\"";
        for (body, receipt) in [
            ("", None),
            ("", Some(&foreign)),
            ("", Some(&other_base)),
            ("", Some(&version)),
            (link, None),
            (large, None),
        ] {
            assert_eq!(
                case.code(&case.runner(body, receipt, 0)),
                error_code::INVALID_RECEIPT
            );
            assert_eq!(
                case.code(&case.runner(body, receipt, 1)),
                error_code::RUNNER_FAILED
            );
        }
    }

    #[test]
    fn a_workspace_that_differs_from_the_receipt_is_refused() {
        for (outcome, body) in [
            ("ready_for_pr", "commit; echo three > lock"),
            ("ready_for_pr", "commit; touch untracked"),
            ("ready_for_pr", "git switch -qc other; commit"),
            ("ready_for_pr", "git switch -q --detach; commit"),
            // No commit of its own.
            ("ready_for_pr", ""),
            // A commit that does not descend from the base.
            (
                "tests_failed",
                "git -c user.name=W -c user.email=w@orbit.test commit -q --amend -m rewritten",
            ),
            ("tests_failed", "commit; rm -rf .git"),
            // A change Git's status does not show.
            (
                "ready_for_pr",
                "commit; git update-index --skip-worktree lock; echo three > lock",
            ),
            (
                "tests_failed",
                "commit; git update-index --assume-unchanged lock; echo three > lock",
            ),
            (
                "noop",
                "git update-index --assume-unchanged lock; echo three > lock",
            ),
            ("noop", "commit"),
            ("noop", "touch untracked"),
        ] {
            for code in [0, 1] {
                if code == 1 && outcome != "tests_failed" {
                    continue;
                }
                let case = Case::new();
                let mut receipt = case.receipt(outcome);
                if body.contains(".git") {
                    receipt["head_commit"] = json!("d".repeat(40));
                }
                assert_eq!(
                    case.code(&case.runner(body, Some(&receipt), code)),
                    error_code::INVALID_WORKSPACE_STATE,
                    "{outcome}: {body}"
                );
            }
        }
        // The receipt names a commit the workspace is not at.
        let case = Case::new();
        let mut receipt = case.receipt("ready_for_pr");
        receipt["head_commit"] = json!("d".repeat(40));
        assert_eq!(
            case.code(&case.runner("commit", Some(&receipt), 0)),
            error_code::INVALID_WORKSPACE_STATE
        );
    }

    #[test]
    fn a_bundle_without_a_runner_uses_the_path_or_is_refused() {
        // This machine has no `swamp` on the fixed `PATH`.
        let case = Case::new();
        let error = case.run(None).expect_err("no runner");
        assert_eq!(error.code(), error_code::RUNNER_MISSING);

        let tools = tempfile::tempdir().unwrap();
        let swamp = tools.path().join("swamp");
        std::fs::write(&swamp, "").unwrap();
        std::fs::set_permissions(&swamp, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let profile = tools.path().join("runtime.sh");
        std::fs::write(&profile, format!("PATH={}:$PATH\n", tools.path().display())).unwrap();
        let find = |bundle: &Path| {
            let done = Command::new("/bin/bash")
                .args(["-ec", &format!("{TOOLS}{FIND_RUNNER}"), "orbit-workflow"])
                .arg(&profile)
                .current_dir(bundle)
                .output()
                .unwrap();
            String::from_utf8(done.stdout).unwrap()
        };
        assert_eq!(find(tools.path()), "swamp");
        let bundle = tempfile::tempdir().unwrap();
        std::fs::create_dir(bundle.path().join("bin")).unwrap();
        std::fs::copy(&swamp, bundle.path().join("bin/swamp")).unwrap();
        assert_eq!(find(bundle.path()), "./bin/swamp");
    }

    #[test]
    fn a_stopped_run_is_cleaned_up_and_keeps_its_cause() {
        for (error, code) in [
            (
                ActionError::coded("incus.operation_timeout", "late"),
                error_code::TIMED_OUT,
            ),
            (
                ActionError::coded("incus.api_failed", "gone"),
                error_code::RUNNER_FAILED,
            ),
            (orbit_proto::rpc::cancelled(), orbit_proto::rpc::CANCELLED),
        ] {
            let mut case = Case::new();
            case.fail_run = Some(error);
            assert_eq!(case.code(&case.runner("", None, 0)), code);
        }
    }

    #[test]
    fn a_process_the_runner_left_is_dead_before_the_workspace_is_judged() {
        let case = Case::new();
        let pid = case.root.path().join("pid");
        // In a session of its own, so no process group reaches it.
        let body = format!(
            "setsid sleep 300 >/dev/null 2>&1 & echo $! > '{}'; sleep 0.2",
            pid.display()
        );
        case.run(Some(&case.runner(&body, Some(&case.receipt("noop")), 0)))
            .unwrap();
        let pid = std::fs::read_to_string(pid).unwrap();
        let alive = std::fs::read(format!("/proc/{}/cmdline", pid.trim()))
            .is_ok_and(|cmdline| !cmdline.is_empty());
        assert!(!alive, "the runner's process still runs");
    }
}
