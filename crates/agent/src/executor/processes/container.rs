//! An Instance container as the system a Process unit lives on, reached through the node's Incus: programs run through
//! `orbit-incus` exec (the REST API), files are written and read through `orbit-host` (`file.ensure` and `file.read` at
//! the instance), and the few file steps neither has (rename, copy, list) run as small commands in the container.
//!
//! The unit lifecycle in [`super::unit`] is the same as on the node. This replaces the `incus exec` and `incus file
//! push` calls that `instance.start` made for Project processes, and follows Orbit's container Processes
//! (`ContainerProcesses`): units, candidates and environment files live in the container's own `/etc`.
//!
//! Arguments are paths, unit names and modes only. File content goes to `orbit-host` as a blob, so a secret never
//! reaches an argument list.

use std::io;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::json;

use super::unit::{Files, Output, Programs};
use crate::executor::instance::incus::{host_error, incus_error, pull_file};

/// How long one command in the container may take. systemd may wait out a unit's stop timeout (90 s by default) before
/// a restart.
const SECS: u64 = 150;

/// The most of each stream a failed step keeps, as on the node.
const MAX_STREAM_BYTES: usize = 64 * 1024;

/// One Instance container in its Incus project.
#[derive(Debug, Clone, PartialEq)]
pub struct Container {
    pub project: String,
    pub name: String,
}

fn path_text(path: &Path) -> io::Result<&str> {
    path.to_str()
        .ok_or_else(|| io::Error::other("the path is not UTF-8"))
}

fn tail(bytes: &[u8]) -> String {
    String::from_utf8_lossy(&bytes[bytes.len().saturating_sub(MAX_STREAM_BYTES)..]).into_owned()
}

impl Container {
    fn at(&self) -> serde_json::Value {
        json!({"instance": {"project": self.project, "name": self.name}})
    }

    /// Runs `argv` in the container as root and answers how it ended.
    fn exec(&self, argv: &[&str]) -> Result<Output, String> {
        let argv: Vec<String> = argv.iter().map(|a| (*a).to_owned()).collect();
        let done = orbit_incus::Inner::node(None)
            .and_then(|incus| {
                incus.exec(
                    &self.project,
                    &self.name,
                    &argv,
                    Instant::now() + Duration::from_secs(SECS),
                )
            })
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
    fn run(&mut self, program: &str, arguments: &[&str]) -> Output {
        let mut argv = vec![program];
        argv.extend_from_slice(arguments);
        self.exec(&argv).unwrap_or_else(|error| Output {
            exit_code: 127,
            stdout: String::new(),
            stderr: format!("exec {program}: {error}"),
        })
    }

    /// `journalctl` streams through the `incus` command, as a Schedule's journal does: the bounded
    /// read (`journal::read_newest_with`) stops it once it has enough or after
    /// `journal::READ_TIMEOUT`.
    fn journalctl(&self) -> Command {
        let mut command = Command::new("incus");
        command.args([
            "exec",
            "--project",
            &self.project,
            &self.name,
            "--",
            super::journal::JOURNALCTL,
        ]);
        command
    }
}

impl Files for Container {
    fn read(&mut self, path: &Path) -> io::Result<Option<String>> {
        let file =
            pull_file(&self.project, &self.name, path_text(path)?).map_err(io::Error::other)?;
        file.map(|(bytes, _)| String::from_utf8(bytes).map_err(io::Error::other))
            .transpose()
    }

    fn write_root(&mut self, path: &Path, content: &str, mode: u32) -> io::Result<()> {
        let mut system = orbit_host::NodeSystem::new();
        let blob = system.blob(content.as_bytes().to_vec());
        orbit_host::file_ensure(
            &system,
            &json!({"state": "file", "at": self.at(), "path": path_text(path)?, "content": blob,
                "owner": {"uid": 0, "gid": 0, "mode": format!("{mode:04o}")}}),
        )
        .map(drop)
        .map_err(|f| io::Error::other(host_error(f)))
    }

    fn make_dir(&mut self, path: &Path, mode: u32) -> io::Result<()> {
        let path = path_text(path)?;
        self.must(&["mkdir", "-p", "--", path])?;
        orbit_host::file_ensure(
            &orbit_host::NodeSystem::new(),
            &json!({"state": "directory", "at": self.at(), "path": path,
                "owner": {"uid": 0, "gid": 0, "mode": format!("{mode:04o}")}}),
        )
        .map(drop)
        .map_err(|f| io::Error::other(host_error(f)))
    }

    fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()> {
        self.must(&["mv", "-f", "-T", "--", path_text(from)?, path_text(to)?])
            .map(drop)
    }

    fn remove(&mut self, path: &Path) -> io::Result<bool> {
        let existed = pull_file(&self.project, &self.name, path_text(path)?)
            .map_err(io::Error::other)?
            .is_some();
        orbit_host::file_ensure(
            &orbit_host::NodeSystem::new(),
            &json!({"state": "absent", "at": self.at(), "path": path_text(path)?}),
        )
        .map_err(|f| io::Error::other(host_error(f)))?;
        Ok(existed)
    }

    fn remove_dir(&mut self, path: &Path) -> io::Result<bool> {
        let out = self.must(&[
            "sh",
            "-c",
            "[ ! -d \"$1\" ] || { rmdir -- \"$1\" && echo removed; }",
            "sh",
            path_text(path)?,
        ])?;
        Ok(out.trim() == "removed")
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
        let out = self.must(&[
            "sh",
            "-c",
            "[ ! -d \"$1\" ] || ls -1A -- \"$1\"",
            "sh",
            path_text(path)?,
        ])?;
        Ok(out
            .lines()
            .filter(|l| !l.is_empty())
            .map(str::to_owned)
            .collect())
    }
}
