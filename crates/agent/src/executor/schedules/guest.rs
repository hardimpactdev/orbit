//! The system a Schedule's files and units live on: an Instance container, reached through the node's Incus. Programs
//! run through `orbit-incus` exec (the REST API); files are written, read and removed through `orbit-host` (`file.ensure`
//! and `file.read` at the instance), as `processes/container.rs` does for Process units. The few steps neither has
//! (`lstat`, rename, list, `chmod`, `mkdir`) run as small commands in the container. The old agent did the same work on
//! its own node's filesystem; tests use a folder and fake `systemctl` and `systemd-analyze` programs (see `tests.rs`).
//!
//! Every command's arguments are paths, unit names, ids and modes. File content, the Schedule's command included, goes
//! to `orbit-host` as an in-memory blob and never into an argument list. Standard error is never read into an error.

use std::io;
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::executor::instance::incus::{host_error, incus_error, pull_file};

/// What `lstat` tells about a path.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Meta {
    pub regular: bool,
    pub directory: bool,
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
}

pub trait Guest {
    /// The path's own metadata (a link is not followed), or `None` when it does not exist.
    fn meta(&mut self, path: &str) -> io::Result<Option<Meta>>;
    fn read(&mut self, path: &str) -> io::Result<String>;
    /// Writes a staged copy with the owner and mode, then renames it over `path`.
    fn write(&mut self, path: &str, content: &str, uid: u32, gid: u32, mode: u32)
    -> io::Result<()>;
    fn rename(&mut self, from: &str, to: &str) -> io::Result<()>;
    /// Removes a file; a missing one is fine.
    fn remove(&mut self, path: &str) -> io::Result<()>;
    /// Makes the folder and its parents.
    fn make_dirs(&mut self, path: &str) -> io::Result<()>;
    fn make_dir(&mut self, path: &str) -> io::Result<()>;
    fn chmod(&mut self, path: &str, mode: u32) -> io::Result<()>;
    /// The names in a folder; none when the folder does not exist.
    fn list(&mut self, path: &str) -> io::Result<Vec<String>>;
    fn group_id(&mut self, name: &str) -> Option<u32>;
    /// Whether `user` can enter `directory`.
    fn runnable(&mut self, user: &str, directory: &str) -> bool;
    fn systemctl(&mut self, arguments: &[&str]) -> bool;
    /// `systemctl is-enabled` or `is-active` of a unit, as it prints it.
    fn unit_state(&mut self, query: &str, unit: &str) -> String;
    fn analyze(&mut self, arguments: &[&str]) -> bool;
    /// The unit's newest journal entries, cut as `process.logs` cuts them.
    fn journal(&mut self, unit: &str, lines: usize, max_bytes: usize) -> io::Result<Vec<u8>>;
}

/// An Instance container.
pub struct Container {
    pub project: String,
    pub name: String,
}

/// How long one command in the container may take.
const SECS: u64 = 60;

struct Ran {
    code: i64,
    stdout: Vec<u8>,
}

/// The `file.ensure` input that writes `content` (a blob reference) to `path` in the container at `at`, with its owner
/// and mode.
fn write_input(at: &Value, path: &str, content: Value, uid: u32, gid: u32, mode: u32) -> Value {
    json!({"state": "file", "at": at, "path": path, "content": content,
        "owner": {"uid": uid, "gid": gid, "mode": format!("{mode:04o}")}})
}

impl Container {
    fn at(&self) -> Value {
        json!({"instance": {"project": self.project, "name": self.name}})
    }

    fn run(&self, argv: &[&str]) -> io::Result<Ran> {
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
            .map_err(|f| io::Error::other(incus_error(f)))?;
        Ok(Ran {
            code: done.code,
            stdout: done.stdout,
        })
    }

    /// Runs `argv`; a failure names only its program.
    fn ok(&self, argv: &[&str]) -> io::Result<Vec<u8>> {
        let ran = self.run(argv)?;
        if ran.code == 0 {
            Ok(ran.stdout)
        } else {
            Err(io::Error::other(format!(
                "{} in the container exited with {}",
                argv[0], ran.code
            )))
        }
    }

    fn succeeds(&self, argv: &[&str]) -> bool {
        self.run(argv).is_ok_and(|r| r.code == 0)
    }

    fn file(&self, input: &Value, system: &orbit_host::NodeSystem) -> io::Result<()> {
        orbit_host::file_ensure(system, input)
            .map(drop)
            .map_err(|f| io::Error::other(host_error(f)))
    }
}

/// Parses `stat -c '%F|%u|%g|%a'`.
fn parse_meta(text: &str) -> io::Result<Meta> {
    let bad = || io::Error::other("stat printed an unexpected line");
    let mut parts = text.trim_end().split('|');
    let kind = parts.next().ok_or_else(bad)?;
    let mut number = |radix| {
        parts
            .next()
            .and_then(|p| u32::from_str_radix(p, radix).ok())
            .ok_or_else(bad)
    };
    let (uid, gid, mode) = (number(10)?, number(10)?, number(8)?);
    Ok(Meta {
        regular: kind == "regular file" || kind == "regular empty file",
        directory: kind == "directory",
        uid,
        gid,
        mode,
    })
}

impl Guest for Container {
    fn meta(&mut self, path: &str) -> io::Result<Option<Meta>> {
        let out = self.ok(&[
            "sh",
            "-c",
            "if [ -e \"$1\" ] || [ -L \"$1\" ]; then stat -c '%F|%u|%g|%a' -- \"$1\"; else echo absent; fi",
            "sh",
            path,
        ])?;
        let text = String::from_utf8_lossy(&out);
        if text.trim() == "absent" {
            return Ok(None);
        }
        parse_meta(&text).map(Some)
    }

    fn read(&mut self, path: &str) -> io::Result<String> {
        let (bytes, _) = pull_file(&self.project, &self.name, path)
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "the file is not there"))?;
        String::from_utf8(bytes).map_err(io::Error::other)
    }

    fn write(
        &mut self,
        path: &str,
        content: &str,
        uid: u32,
        gid: u32,
        mode: u32,
    ) -> io::Result<()> {
        let mut system = orbit_host::NodeSystem::new();
        let blob = system.blob(content.as_bytes().to_vec());
        self.file(
            &write_input(&self.at(), path, blob, uid, gid, mode),
            &system,
        )
    }

    fn rename(&mut self, from: &str, to: &str) -> io::Result<()> {
        self.ok(&["mv", "-f", "-T", "--", from, to]).map(drop)
    }

    fn remove(&mut self, path: &str) -> io::Result<()> {
        self.file(
            &json!({"state": "absent", "at": self.at(), "path": path}),
            &orbit_host::NodeSystem::new(),
        )
    }

    fn make_dirs(&mut self, path: &str) -> io::Result<()> {
        self.ok(&["mkdir", "-p", "--", path]).map(drop)
    }

    fn make_dir(&mut self, path: &str) -> io::Result<()> {
        self.ok(&["mkdir", "--", path]).map(drop)
    }

    fn chmod(&mut self, path: &str, mode: u32) -> io::Result<()> {
        self.ok(&["chmod", &format!("{mode:o}"), "--", path])
            .map(drop)
    }

    fn list(&mut self, path: &str) -> io::Result<Vec<String>> {
        let out = self.ok(&[
            "sh",
            "-c",
            "[ ! -d \"$1\" ] || ls -1A -- \"$1\"",
            "sh",
            path,
        ])?;
        Ok(String::from_utf8_lossy(&out)
            .lines()
            .filter(|l| !l.is_empty())
            .map(str::to_owned)
            .collect())
    }

    fn group_id(&mut self, name: &str) -> Option<u32> {
        let out = self.ok(&["getent", "group", "--", name]).ok()?;
        String::from_utf8_lossy(&out)
            .split(':')
            .nth(2)
            .and_then(|gid| gid.trim().parse().ok())
    }

    fn runnable(&mut self, user: &str, directory: &str) -> bool {
        self.succeeds(&["runuser", "-u", user, "--", "test", "-d", directory])
    }

    fn systemctl(&mut self, arguments: &[&str]) -> bool {
        let mut argv = vec!["systemctl"];
        argv.extend_from_slice(arguments);
        self.succeeds(&argv)
    }

    fn unit_state(&mut self, query: &str, unit: &str) -> String {
        self.run(&["systemctl", query, "--", unit])
            .map(|r| String::from_utf8_lossy(&r.stdout).trim().to_owned())
            .unwrap_or_default()
    }

    fn analyze(&mut self, arguments: &[&str]) -> bool {
        let mut argv = vec!["systemd-analyze"];
        argv.extend_from_slice(arguments);
        self.succeeds(&argv)
    }

    /// `journalctl` streams through the `incus` command, as a Process unit's journal does: the bounded read stops it
    /// once it has enough.
    fn journal(&mut self, unit: &str, lines: usize, max_bytes: usize) -> io::Result<Vec<u8>> {
        let mut command = Command::new("incus");
        command.args([
            "exec",
            "--project",
            &self.project,
            &self.name,
            "--",
            "journalctl",
        ]);
        crate::executor::processes::journal::read_newest_with(command, unit, lines, max_bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A write hands the content to `orbit-host` as a blob at the instance, with the owner and the mode; the content
    /// (a Schedule's command) is in no argument.
    #[test]
    fn writes_go_to_the_host_file_primitive_as_a_blob() {
        let c = Container {
            project: "orbit-instances".into(),
            name: "instance-7".into(),
        };
        let mut system = orbit_host::NodeSystem::new();
        let secret = "php artisan run --token=s3cret";
        let blob = system.blob(secret.as_bytes().to_vec());
        let input = write_input(
            &c.at(),
            "/etc/orbit/schedules/x.sh",
            blob.clone(),
            0,
            33,
            0o750,
        );
        assert_eq!(
            input,
            json!({"state": "file", "at": {"instance": {"project": "orbit-instances", "name": "instance-7"}},
                "path": "/etc/orbit/schedules/x.sh", "content": blob,
                "owner": {"uid": 0, "gid": 33, "mode": "0750"}})
        );
        assert!(!input.to_string().contains("s3cret"));
        assert_eq!(
            write_input(&c.at(), "/u", json!(null), 0, 0, 0o644)["owner"]["mode"],
            "0644"
        );
    }

    #[test]
    fn stat_lines_parse() {
        assert_eq!(
            parse_meta("regular file|0|33|750\n").unwrap(),
            Meta {
                regular: true,
                directory: false,
                uid: 0,
                gid: 33,
                mode: 0o750
            }
        );
        let link = parse_meta("symbolic link|0|0|777").unwrap();
        assert!(!link.regular && !link.directory);
        assert!(parse_meta("directory|0|0|4711").unwrap().directory);
        assert_eq!(parse_meta("directory|0|0|4711").unwrap().mode, 0o4711);
        assert!(parse_meta("regular file|x|0|644").is_err());
    }
}
