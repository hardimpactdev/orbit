//! Process units inside an Instance. The agent stages file content over Incus and publishes the unit
//! and its systemd state in one exec.

use std::io;
use std::path::Path;
#[cfg(test)]
use std::process::Command;
use std::time::{Duration, Instant};

use orbit_incus::{FileKind, FileOwner, FilePath, Local, LocalCommand};

use super::unit::{
    self, Control, Converged, Desired, Files, Node, Output, ProcessError, Programs, UNIT_MODE,
};
use crate::executor::instance::incus::incus_error;

/// How long one command in the container may take. systemd may wait out a unit's stop timeout (90 s by default) before
/// a restart.
const SECS: u64 = 150;

/// The most of each stream a failed step keeps, as on the node.
const MAX_STREAM_BYTES: usize = 64 * 1024;

/// One Instance container in its Incus project.
#[derive(Debug, Clone)]
pub struct Container {
    pub project: String,
    pub name: String,
    client: Local,
    #[cfg(test)]
    runner: Option<TestRunner>,
}

fn path_text(path: &Path) -> io::Result<&str> {
    path.to_str()
        .ok_or_else(|| io::Error::other("the path is not UTF-8"))
}

fn tail(bytes: &[u8]) -> String {
    String::from_utf8_lossy(&bytes[bytes.len().saturating_sub(MAX_STREAM_BYTES)..]).into_owned()
}

impl Container {
    pub fn new(project: String, name: String) -> Self {
        Self {
            project,
            name,
            client: Local::default(),
            #[cfg(test)]
            runner: None,
        }
    }

    pub fn journal(&self) -> crate::executor::logs::journal::Guest {
        crate::executor::logs::journal::Guest {
            project: self.project.clone(),
            name: self.name.clone(),
        }
    }

    fn file<'a>(&'a self, path: &'a Path) -> io::Result<FilePath<'a>> {
        FilePath::new(&self.project, &self.name, path_text(path)?).map_err(file_error)
    }

    /// Runs `argv` in the container as root and answers how it ended.
    fn exec(&self, argv: &[&str]) -> Result<Output, String> {
        #[cfg(test)]
        if let Some(runner) = &self.runner {
            return runner.exec(argv);
        }
        let argv: Vec<String> = argv.iter().map(|a| (*a).to_owned()).collect();
        let done = self
            .client
            .exec(
                &self.project,
                &self.name,
                &LocalCommand {
                    argv: &argv,
                    uid: 0,
                    gid: 0,
                    cwd: "/",
                    stdin: None,
                    max_output: MAX_STREAM_BYTES,
                },
                deadline(),
            )
            .map_err(incus_error)?;
        Ok(Output {
            exit_code: i32::try_from(done.code).unwrap_or(-1),
            stdout: tail(&done.stdout),
            stderr: orbit_redact::redact_tail_bytes(
                &String::from_utf8_lossy(&done.stderr),
                MAX_STREAM_BYTES,
            ),
        })
    }

    /// Runs `argv`; a failure carries the program's name and the end of its standard error.
    fn must(&self, argv: &[&str]) -> io::Result<String> {
        let output = self.exec(argv).map_err(io::Error::other)?;
        if output.exit_code == 0 {
            return Ok(output.stdout);
        }
        Err(io::Error::other(format!(
            "{} in the container exited with {}: {}",
            argv[0],
            output.exit_code,
            orbit_redact::redact_tail(&output.stderr, 5)
        )))
    }
}

impl Programs for Container {
    fn check_account(&mut self, _user: &str) -> Result<(), ProcessError> {
        // The guest verifies the account in the same exec that applies the unit.
        Ok(())
    }

    fn converge<F: Files>(
        node: &mut Node<Self, F>,
        spec: &super::render::Spec,
        files: &super::render::Files,
        desired: Desired,
    ) -> Result<Converged, ProcessError> {
        let unit = &files.unit;
        let current = node.owned_unit(spec.id, unit, "inspect-unit", unit::converge_failed)?;
        let changed = current.as_deref() != Some(&files.content);
        let candidate = unit::candidate_path(node, unit);
        let backup = unit::backup_path(node, unit);
        let installed = node.units.join(unit);
        let file_failure =
            |step: &str, error: io::Error| unit::converge_failed(step.into(), Output::io(&error));
        if changed {
            node.files
                .make_dir(&node.candidates, 0o755)
                .map_err(|error| file_failure("prepare-unit-candidate", error))?;
            node.files
                .write_root(&candidate, &files.content, UNIT_MODE)
                .map_err(|error| file_failure("stage-unit", error))?;
        }
        let path = |path| path_text(path).map_err(|error| file_failure("stage-unit", error));
        let output = node.programs.run(
            "sh",
            &[
                "-c",
                APPLY_UNIT,
                "sh",
                &spec.user,
                unit,
                path(&candidate)?,
                path(&installed)?,
                path(&backup)?,
                if changed {
                    if current.is_some() {
                        "replace"
                    } else {
                        "create"
                    }
                } else {
                    "reload"
                },
                if desired == Desired::Running {
                    "running"
                } else {
                    "stopped"
                },
            ],
        );
        if output.exit_code != 0 {
            if changed {
                let _ = node.files.remove(&candidate);
            }
            return Err(activation_error(
                output,
                &spec.user,
                unit,
                current.is_some() && changed,
                changed,
                desired,
            ));
        }
        let mut lines = output.stdout.lines();
        let state = lines.next().unwrap_or("unknown").to_owned();
        let backup_left = lines.next() == Some("backup-left");
        Ok(Converged {
            changed,
            state,
            backup_left,
        })
    }

    fn control_unit<F: Files>(
        node: &mut Node<Self, F>,
        change: Control,
        process_id: u64,
        unit: &str,
    ) -> Result<String, ProcessError> {
        let (step, fail): (&str, unit::Fail) = match change {
            Control::Start => ("start", unit::start_failed),
            Control::Stop => ("stop", unit::stop_failed),
            Control::Restart => ("restart", unit::restart_failed),
        };
        if node.owned_unit(process_id, unit, step, fail)?.is_none() {
            return Err(ProcessError::NotFound { step: step.into() });
        }
        let script = r#"
fail() { printf '%s\n' "$1"; exit 99; }
case "$1" in
    start) systemctl enable --no-reload --quiet -- "$2" >/dev/null || fail start
           systemctl reset-failed -- "$2" 2>/dev/null || :
           systemctl start -- "$2" >/dev/null || fail start ;;
    stop) systemctl disable --no-reload --quiet -- "$2" >/dev/null || fail stop
          systemctl stop -- "$2" >/dev/null || fail stop ;;
    restart) systemctl enable --no-reload --quiet -- "$2" >/dev/null || fail restart-enable
             systemctl reset-failed -- "$2" 2>/dev/null || :
             systemctl restart -- "$2" >/dev/null || fail restart ;;
esac
exec systemctl is-active -- "$2"
"#;
        let output = node.programs.run("sh", &["-c", script, "sh", step, unit]);
        if output.exit_code == 99 || output.exit_code == 127 {
            let failed = output.stdout.trim();
            return Err(fail(
                if failed.is_empty() { step } else { failed }.into(),
                output,
            ));
        }
        unit::process_state(output)
    }

    fn create_stopped_batch<F: Files>(
        node: &mut Node<Self, F>,
        batch: &[(&super::render::Spec, &super::render::Files)],
    ) -> Option<Result<Vec<Converged>, ProcessError>> {
        if batch.len() < 2 {
            return None;
        }
        // Only take the fast path when every unit is brand-new (absent on disk) and shares one account.
        let user = &batch[0].0.user;
        if batch.iter().any(|(spec, _)| &spec.user != user) {
            return None;
        }
        for (spec, files) in batch {
            match node.owned_unit(spec.id, &files.unit, "inspect-unit", unit::converge_failed) {
                Ok(None) => {}
                Ok(Some(_)) => return None,
                Err(error) => return Some(Err(error)),
            }
        }
        let file_failure =
            |step: &str, error: io::Error| unit::converge_failed(step.into(), Output::io(&error));
        if let Err(error) = node
            .files
            .make_dir(&node.candidates, 0o755)
            .map_err(|error| file_failure("prepare-unit-candidate", error))
        {
            return Some(Err(error));
        }
        let mut staged_paths: Vec<std::path::PathBuf> = Vec::with_capacity(batch.len());
        let mut args: Vec<String> = vec![
            "-c".into(),
            INSTALL_STOPPED_BATCH.into(),
            "sh".into(),
            user.clone(),
        ];
        for (_, files) in batch {
            let candidate = unit::candidate_path(node, &files.unit);
            let installed = node.units.join(&files.unit);
            if let Err(error) = node
                .files
                .write_root(&candidate, &files.content, UNIT_MODE)
                .map_err(|error| file_failure("stage-unit", error))
            {
                for p in &staged_paths {
                    let _ = node.files.remove(p);
                }
                return Some(Err(error));
            }
            staged_paths.push(candidate.clone());
            let Ok(cand_str) = path_text(&candidate).map(str::to_owned) else {
                for p in &staged_paths {
                    let _ = node.files.remove(p);
                }
                return Some(Err(file_failure(
                    "stage-unit",
                    io::Error::other("non-UTF-8 path"),
                )));
            };
            let Ok(inst_str) = path_text(&installed).map(str::to_owned) else {
                for p in &staged_paths {
                    let _ = node.files.remove(p);
                }
                return Some(Err(file_failure(
                    "stage-unit",
                    io::Error::other("non-UTF-8 path"),
                )));
            };
            args.push(cand_str);
            args.push(inst_str);
        }
        let argv: Vec<&str> = args.iter().map(String::as_str).collect();
        let output = node.programs.run("sh", &argv);
        if output.exit_code != 0 {
            for p in &staged_paths {
                let _ = node.files.remove(p);
            }
            // Fall back to the per-unit path so the caller surfaces exact per-unit attribution.
            return None;
        }
        Some(Ok(batch
            .iter()
            .map(|_| Converged {
                changed: true,
                state: "inactive".into(),
                backup_left: false,
            })
            .collect()))
    }

    fn run(&mut self, program: &str, arguments: &[&str]) -> Output {
        let mut argv = vec![program];
        argv.extend_from_slice(arguments);
        self.exec(&argv).unwrap_or_else(|error| Output {
            exit_code: 127,
            stdout: String::new(),
            stderr: format!("exec {program}: {error}"),
        })
    }

    fn read_journal(&self, unit: &str, lines: usize, max_bytes: usize) -> io::Result<Vec<u8>> {
        self.journal().snapshot(unit, lines, max_bytes)
    }
}

impl Files for Container {
    fn read(&mut self, path: &Path) -> io::Result<Option<String>> {
        let mut bytes = Vec::new();
        self.client
            .get_file(self.file(path)?, &mut bytes, deadline())
            .map_err(file_error)?
            .map(|_| String::from_utf8(bytes).map_err(io::Error::other))
            .transpose()
    }

    fn write_root(&mut self, path: &Path, content: &str, mode: u32) -> io::Result<()> {
        let path = self.file(path)?;
        let owner = root_owner(mode);
        let deadline = deadline();
        if let Some(info) = self.client.stat_file(path, deadline).map_err(file_error)?
            && (info.kind != FileKind::File || info.owner != owner)
        {
            return Err(io::Error::other(
                "the existing file has unexpected ownership or mode",
            ));
        }
        self.client
            .publish_file(path, owner, content.as_bytes(), deadline)
            .map_err(file_error)
    }

    fn make_dir(&mut self, path: &Path, mode: u32) -> io::Result<()> {
        let location = self.file(path)?;
        let owner = root_owner(mode);
        let deadline = deadline();
        match self
            .client
            .stat_file(location, deadline)
            .map_err(file_error)?
        {
            Some(info) if info.kind == FileKind::Directory && info.owner == owner => return Ok(()),
            Some(_) => {
                return Err(io::Error::other(
                    "the existing directory has unexpected ownership or mode",
                ));
            }
            None => {}
        }
        self.client
            .make_dir(location, owner, deadline)
            .map_err(file_error)
    }

    fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()> {
        self.must(&["mv", "-f", "-T", "--", path_text(from)?, path_text(to)?])
            .map(drop)
    }

    fn remove(&mut self, path: &Path) -> io::Result<bool> {
        self.client
            .delete_file(self.file(path)?, deadline())
            .map_err(file_error)
    }

    fn remove_dir(&mut self, path: &Path) -> io::Result<bool> {
        self.remove(path)
    }

    fn copy_preserving(&mut self, from: &Path, to: &Path) -> io::Result<()> {
        self.must(&[
            "cp",
            "--preserve=mode,ownership,timestamps",
            "--",
            path_text(from)?,
            path_text(to)?,
        ])
        .map(drop)
    }

    fn list(&mut self, path: &Path) -> io::Result<Vec<String>> {
        self.client
            .list_files(self.file(path)?, deadline())
            .map_err(file_error)
    }
}

fn file_error(failure: orbit_incus::Failure) -> io::Error {
    io::Error::other(incus_error(failure))
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(SECS)
}

fn root_owner(mode: u32) -> FileOwner {
    FileOwner {
        uid: 0,
        gid: 0,
        mode,
    }
}

// Files on the live unit's filesystem are renamed atomically. Rollback and its systemd commands share the exec.
// Arguments contain only validated names and paths. Unit and environment content travel through the file API.
const APPLY_UNIT: &str = r#"
user=$1 unit=$2 candidate=$3 installed=$4 backup=$5 change=$6 desired=$7
fail() { printf '%s\n' "$1"; exit 1; }
getent passwd -- "$user" >/dev/null
case $? in 0) ;; 2) fail no-account ;; *) fail check-account ;; esac
state() {
    current=$(systemctl is-active -- "$unit") && { printf '%s\n' "${current:-unknown}"; return; }
    case "$current" in
        active|reloading|inactive|failed|activating|deactivating|maintenance) printf '%s\n' "$current" ;;
        *) return 1 ;;
    esac
}
reload() { systemctl daemon-reload >/dev/null; }
restore() {
    if [ "$change" = replace ]; then mv -f -T -- "$backup" "$installed" || fail restore-unit
    else rm -f -- "$installed" || fail restore-unit; fi
    reload || fail rollback-daemon-reload
}
if [ "$change" = reload ]; then
    current=$(state) || fail status
    case "$desired:$current" in running:active|stopped:inactive) printf '%s\n' "$current"; exit 0 ;; esac
else
    systemd-analyze verify "$candidate" >/dev/null || fail verify-unit
    if [ "$change" = replace ]; then
        # The rollback puts the replaced unit back in the state it had, not the desired one.
        was_enabled=no; systemctl is-enabled --quiet -- "$unit" && was_enabled=yes
        was_active=no; systemctl is-active --quiet -- "$unit" && was_active=yes
        cp --preserve=mode,ownership,timestamps -- "$installed" "$backup" || fail backup-unit
    fi
    mv -f -T -- "$candidate" "$installed" || fail activate-unit
fi
if ! reload; then
    [ "$change" = reload ] || restore
    fail daemon-reload
fi
activate() {
    if [ "$desired" = stopped ]; then
        if [ "$change" != create ]; then
            systemctl disable --no-reload --quiet -- "$unit" >/dev/null && systemctl stop -- "$unit" >/dev/null
        fi
    else
        systemctl enable --no-reload --quiet -- "$unit" >/dev/null || return
        # A Process that kept dying has used up systemd's starts, and this one is asked for.
        systemctl reset-failed -- "$unit" 2>/dev/null || :
        systemctl restart -- "$unit" >/dev/null
    fi
}
if ! activate; then
    if [ "$change" != reload ]; then
        systemctl disable --now -- "$unit" >/dev/null || fail stop-replacement-unit
        restore
        if [ "$change" = replace ]; then
            if [ "$was_enabled" = yes ]; then verb=enable; else verb=disable; fi
            systemctl "$verb" --quiet -- "$unit" >/dev/null || fail restore-service-state
            if [ "$was_active" = yes ]; then
                systemctl start -- "$unit" >/dev/null || fail restore-service-state
            fi
        fi
    fi
    if [ "$desired" = stopped ]; then fail stop; else fail start; fi
fi
current=$(state) || fail status
printf '%s\n' "$current"
if [ "$change" = replace ] && ! rm -f -- "$backup"; then printf '%s\n' backup-left; fi
"#;

// Verifies and installs multiple brand-new stopped units in one guest exec with a single `systemd-analyze verify`
// and a single `systemctl daemon-reload`. On reload failure every moved unit is removed before reloading again.
const INSTALL_STOPPED_BATCH: &str = r#"
user=$1; shift
fail() { printf '%s\n' "$1"; exit 1; }
getent passwd -- "$user" >/dev/null
case $? in 0) ;; 2) fail no-account ;; *) fail check-account ;; esac
# Collect candidate paths ($1, $3, ...) for a single systemd-analyze verify pass.
cands=""
i=1
for arg in "$@"; do
    if [ $((i % 2)) -eq 1 ]; then
        cands="$cands $arg"
    fi
    i=$((i + 1))
done
# Unit candidate paths are validated Orbit unit tokens without spaces.
# shellcheck disable=SC2086
systemd-analyze verify $cands >/dev/null || fail verify-unit
moved=""
while [ $# -ge 2 ]; do
    cand=$1; inst=$2; shift 2
    mv -f -T -- "$cand" "$inst" || {
        for p in $moved; do rm -f -- "$p"; done
        fail activate-unit
    }
    moved="$moved $inst"
done
if ! systemctl daemon-reload >/dev/null; then
    for p in $moved; do rm -f -- "$p" || fail restore-unit; done
    systemctl daemon-reload >/dev/null || fail rollback-daemon-reload
    fail daemon-reload
fi
"#;

fn activation_error(
    output: Output,
    user: &str,
    unit: &str,
    replacing: bool,
    restored: bool,
    desired: Desired,
) -> ProcessError {
    let step = output.stdout.trim().to_owned();
    match step.as_str() {
        "no-account" => unit::invalid(&format!("no account {user} on the system")),
        "verify-unit" => ProcessError::CandidateInvalid {
            step,
            artifact: unit.into(),
            output,
        },
        "daemon-reload" => ProcessError::ActivationFailed { step, output },
        "stop-replacement-unit" => ProcessError::RecoveryRequired { step, output },
        "restore-unit" | "rollback-daemon-reload" | "restore-service-state" => {
            ProcessError::RollbackFailed { step, output }
        }
        "status" => ProcessError::StatusFailed { step, output },
        "start" | "stop" if replacing => ProcessError::ActivationFailed { step, output },
        "start" if desired == Desired::Running => ProcessError::StartFailed {
            step,
            restored,
            output,
        },
        "stop" if desired == Desired::Stopped => ProcessError::StopFailed {
            step,
            restored,
            output,
        },
        _ => unit::converge_failed(
            if step.is_empty() {
                "apply-unit".into()
            } else {
                step
            },
            output,
        ),
    }
}

#[cfg(test)]
#[derive(Debug, Clone)]
struct TestRunner {
    calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    path: String,
}

#[cfg(test)]
impl TestRunner {
    fn exec(&self, argv: &[&str]) -> Result<Output, String> {
        self.calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let output = Command::new(argv[0])
            .args(&argv[1..])
            .env("PATH", &self.path)
            .output()
            .map_err(|error| error.to_string())?;
        Ok(Output {
            exit_code: output.status.code().unwrap_or(-1),
            stdout: tail(&output.stdout),
            stderr: tail(&output.stderr),
        })
    }
}

#[cfg(test)]
#[test]
fn changing_a_container_process_uses_one_exec() {
    use super::render::{Placement, Spec};
    use std::{
        collections::BTreeMap,
        fs,
        os::unix::fs::PermissionsExt as _,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    let scratch = tempfile::tempdir().expect("scratch unit store");
    let root = scratch.path();
    let units = root.join("units");
    let bin = root.join("bin");
    fs::create_dir(&units).expect("unit folder");
    fs::create_dir(&bin).expect("fake programs");
    for (name, script) in [
        ("getent", "#!/bin/sh\nexit 0\n"),
        ("systemd-analyze", "#!/bin/sh\nexit 0\n"),
        (
            "systemctl",
            "#!/bin/sh\necho \"$*\" >>\"$0.log\"\nif [ \"$1\" = is-active ]; then echo active; fi\n[ \"$1\" != reset-failed ]\n",
        ),
    ] {
        let path = bin.join(name);
        fs::write(&path, script).expect("fake program");
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("make it executable");
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let mut guest = Container::new("orbit-dev".into(), "instance-7".into());
    guest.runner = Some(TestRunner {
        calls: Arc::clone(&calls),
        path: format!("{}:/usr/bin:/bin", bin.display()),
    });
    let mut node = Node {
        prefix: "orbit".into(),
        units,
        candidates: root.join("candidates"),
        programs: guest,
        files: unit::Local,
    };
    let mut spec = Spec {
        id: 7,
        name: "queue".into(),
        user: "agent".into(),
        working_directory: Some("/srv/workspace".into()),
        command: vec!["/usr/bin/true".into()],
        environment: BTreeMap::new(),
        required_mount_paths: Vec::new(),
        restart_policy: "on-failure".into(),
        environment_file: None,
        instance_env: None,
        placement: Placement::Container {
            home: "/home/agent".into(),
            path: "/usr/bin:/bin".into(),
        },
    };
    let env = root.join("env");
    let env = env.to_str().expect("UTF-8 path");
    super::create(&mut node, env, spec.clone(), true).expect("create a Process");
    let before = calls.load(Ordering::Relaxed);
    spec.command = vec!["/usr/bin/false".into()];
    let updated = super::create(&mut node, env, spec.clone(), true).expect("update the Process");
    assert_eq!(
        calls.load(Ordering::Relaxed) - before,
        1,
        "container exec calls for one update"
    );
    assert_eq!(updated["changed"], true);
    assert_eq!(updated["state"], "active");
    // Its earlier starts must not count against one that is asked for, and systemd may have none to forget.
    let last_calls = |expected: [&str; 4]| {
        let log = fs::read_to_string(bin.join("systemctl.log")).expect("systemctl calls");
        let verbs: Vec<_> = log.lines().filter_map(|l| l.split(' ').next()).collect();
        assert!(verbs.ends_with(&expected), "{verbs:?}");
    };
    last_calls(["enable", "reset-failed", "restart", "is-active"]);
    let before = calls.load(Ordering::Relaxed);
    let restarted = Container::control_unit(
        &mut node,
        Control::Restart,
        7,
        "orbit-process-7-queue.service",
    )
    .expect("restart the Process");
    assert_eq!(restarted, "active");
    last_calls(["enable", "reset-failed", "restart", "is-active"]);
    assert_eq!(
        calls.load(Ordering::Relaxed) - before,
        1,
        "container exec calls for one restart"
    );
    let unit = "orbit-process-7-queue.service";
    let started = Container::control_unit(&mut node, Control::Start, 7, unit);
    assert_eq!(started.expect("start the Process"), "active");
    last_calls(["enable", "reset-failed", "start", "is-active"]);
    assert!(
        fs::read_to_string(node.units.join("orbit-process-7-queue.service"))
            .expect("the live unit")
            .contains("/usr/bin/false")
    );

    // Batch creating two brand-new stopped units uses one single exec.
    let spec_a = Spec {
        id: 21,
        name: "queue".into(),
        ..spec.clone()
    };
    let spec_b = Spec {
        id: 22,
        name: "vp-dev".into(),
        ..spec
    };
    let files_a = super::render::render(&spec_a, "orbit", env).unwrap();
    let files_b = super::render::render(&spec_b, "orbit", env).unwrap();
    let before = calls.load(Ordering::Relaxed);
    let batch =
        Container::create_stopped_batch(&mut node, &[(&spec_a, &files_a), (&spec_b, &files_b)])
            .expect("batch path used")
            .expect("batch succeeded");
    assert_eq!(batch.len(), 2);
    assert_eq!(
        calls.load(Ordering::Relaxed) - before,
        1,
        "batch install of two stopped units uses one container exec"
    );
    assert!(node.units.join("orbit-process-21-queue.service").exists());
    assert!(node.units.join("orbit-process-22-vp-dev.service").exists());
}

/// A replacement that does not start puts the previous unit back as it was: a stopped, disabled unit stays stopped.
#[cfg(test)]
#[test]
fn a_failed_container_replacement_restores_the_previous_state() {
    use super::render::{Placement, Spec};
    use std::{collections::BTreeMap, fs, os::unix::fs::PermissionsExt as _, sync::Arc};

    let scratch = tempfile::tempdir().expect("scratch unit store");
    let root = scratch.path();
    let units = root.join("units");
    let bin = root.join("bin");
    let log = root.join("systemctl.log");
    fs::create_dir(&units).expect("unit folder");
    fs::create_dir(&bin).expect("fake programs");
    let systemctl = format!(
        "#!/bin/sh\necho \"$*\" >> {log}\ncase \"$1\" in\n\
         is-active) [ \"$2\" = --quiet ] && exit 3; echo inactive; exit 3 ;;\n\
         is-enabled) exit 1 ;;\n\
         restart) exit 1 ;;\nesac\nexit 0\n",
        log = log.display()
    );
    for (name, script) in [
        ("getent", "#!/bin/sh\nexit 0\n".to_owned()),
        ("systemd-analyze", "#!/bin/sh\nexit 0\n".to_owned()),
        ("systemctl", systemctl),
    ] {
        let path = bin.join(name);
        fs::write(&path, script).expect("fake program");
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("make it executable");
    }
    let mut guest = Container::new("orbit-dev".into(), "instance-7".into());
    guest.runner = Some(TestRunner {
        calls: Arc::default(),
        path: format!("{}:/usr/bin:/bin", bin.display()),
    });
    let mut node = Node {
        prefix: "orbit".into(),
        units: units.clone(),
        candidates: root.join("candidates"),
        programs: guest,
        files: unit::Local,
    };
    let mut spec = Spec {
        id: 7,
        name: "queue".into(),
        user: "agent".into(),
        working_directory: Some("/srv/workspace".into()),
        command: vec!["/usr/bin/true".into()],
        environment: BTreeMap::new(),
        required_mount_paths: Vec::new(),
        restart_policy: "on-failure".into(),
        environment_file: None,
        instance_env: None,
        placement: Placement::Container {
            home: "/home/agent".into(),
            path: "/usr/bin:/bin".into(),
        },
    };
    let env = root.join("env");
    let env = env.to_str().expect("UTF-8 path");
    super::create(&mut node, env, spec.clone(), false).expect("create a stopped Process");
    let installed = units.join("orbit-process-7-queue.service");
    assert_eq!(
        fs::metadata(&installed).unwrap().permissions().mode() & 0o777,
        0o600
    );
    fs::write(&log, "").unwrap();

    spec.command = vec!["/usr/bin/false".into()];
    assert!(super::create(&mut node, env, spec, true).is_err());
    let calls = fs::read_to_string(&log).unwrap();
    let calls: Vec<&str> = calls.lines().collect();
    assert!(
        calls.ends_with(&[
            "disable --now -- orbit-process-7-queue.service",
            "daemon-reload",
            "disable --quiet -- orbit-process-7-queue.service",
        ]),
        "{calls:?}"
    );
    assert!(
        !calls.iter().any(|call| call.starts_with("start ")),
        "{calls:?}"
    );
    assert!(
        fs::read_to_string(&installed)
            .unwrap()
            .contains("/usr/bin/true")
    );
}
