//! The system a Schedule's files and units live on: an Instance container, reached through
//! `incus exec`. The old agent did the same work on its own node's filesystem; tests use a folder
//! and fake `systemctl` and `systemd-analyze` programs (see `tests.rs`).
//!
//! Every command's arguments are paths, unit names, ids and modes; file content and the
//! Schedule's command go on standard input. Standard error is never read into an error.

use std::io::{self, Write as _};
use std::process::{Command, Stdio};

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
    code: Option<i32>,
    stdout: Vec<u8>,
}

impl Container {
    fn command(&self, argv: &[&str]) -> Command {
        let mut command = Command::new("timeout");
        command
            .args(["--kill-after=10", &SECS.to_string()])
            .args([
                "incus",
                "exec",
                "--project",
                &self.project,
                &self.name,
                "--",
            ])
            .args(argv);
        command
    }

    fn run(&self, argv: &[&str], stdin: Option<&[u8]>) -> io::Result<Ran> {
        let mut child = self
            .command(argv)
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let written = match (stdin, child.stdin.take()) {
            (Some(bytes), Some(mut pipe)) => pipe.write_all(bytes),
            _ => Ok(()),
        };
        let out = child.wait_with_output()?;
        written?;
        Ok(Ran {
            code: out.status.code(),
            stdout: out.stdout,
        })
    }

    /// Runs `argv`; a failure names only its program.
    fn ok(&self, argv: &[&str], stdin: Option<&[u8]>) -> io::Result<Vec<u8>> {
        let ran = self.run(argv, stdin)?;
        if ran.code == Some(0) {
            Ok(ran.stdout)
        } else {
            Err(io::Error::other(format!(
                "{} in the container exited with {:?}",
                argv[0], ran.code
            )))
        }
    }

    fn succeeds(&self, argv: &[&str]) -> bool {
        self.run(argv, None).is_ok_and(|r| r.code == Some(0))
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
        let out = self.ok(
            &[
                "sh",
                "-c",
                "if [ -e \"$1\" ] || [ -L \"$1\" ]; then stat -c '%F|%u|%g|%a' -- \"$1\"; else echo absent; fi",
                "sh",
                path,
            ],
            None,
        )?;
        let text = String::from_utf8_lossy(&out);
        if text.trim() == "absent" {
            return Ok(None);
        }
        parse_meta(&text).map(Some)
    }

    fn read(&mut self, path: &str) -> io::Result<String> {
        let out = self.ok(&["cat", "--", path], None)?;
        String::from_utf8(out).map_err(io::Error::other)
    }

    fn write(
        &mut self,
        path: &str,
        content: &str,
        uid: u32,
        gid: u32,
        mode: u32,
    ) -> io::Result<()> {
        let (uid, gid, mode) = (uid.to_string(), gid.to_string(), format!("{mode:o}"));
        self.ok(
            &[
                "sh",
                "-c",
                "set -e; staged=\"$1.orbit-new-$$\"; trap 'rm -f -- \"$staged\"' EXIT; umask 077; \
                 cat > \"$staged\"; chown \"$2:$3\" -- \"$staged\"; chmod \"$4\" -- \"$staged\"; \
                 mv -f -T -- \"$staged\" \"$1\"; trap - EXIT",
                "sh",
                path,
                &uid,
                &gid,
                &mode,
            ],
            Some(content.as_bytes()),
        )
        .map(|_| ())
    }

    fn rename(&mut self, from: &str, to: &str) -> io::Result<()> {
        self.ok(&["mv", "-f", "-T", "--", from, to], None)
            .map(|_| ())
    }

    fn remove(&mut self, path: &str) -> io::Result<()> {
        self.ok(&["rm", "-f", "--", path], None).map(|_| ())
    }

    fn make_dirs(&mut self, path: &str) -> io::Result<()> {
        self.ok(&["mkdir", "-p", "--", path], None).map(|_| ())
    }

    fn make_dir(&mut self, path: &str) -> io::Result<()> {
        self.ok(&["mkdir", "--", path], None).map(|_| ())
    }

    fn chmod(&mut self, path: &str, mode: u32) -> io::Result<()> {
        self.ok(&["chmod", &format!("{mode:o}"), "--", path], None)
            .map(|_| ())
    }

    fn list(&mut self, path: &str) -> io::Result<Vec<String>> {
        let out = self.ok(
            &[
                "sh",
                "-c",
                "[ ! -d \"$1\" ] || ls -1A -- \"$1\"",
                "sh",
                path,
            ],
            None,
        )?;
        Ok(String::from_utf8_lossy(&out)
            .lines()
            .filter(|l| !l.is_empty())
            .map(str::to_owned)
            .collect())
    }

    fn group_id(&mut self, name: &str) -> Option<u32> {
        let out = self.ok(&["getent", "group", "--", name], None).ok()?;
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
        self.run(&["systemctl", query, "--", unit], None)
            .map(|r| String::from_utf8_lossy(&r.stdout).trim().to_owned())
            .unwrap_or_default()
    }

    fn analyze(&mut self, arguments: &[&str]) -> bool {
        let mut argv = vec!["systemd-analyze"];
        argv.extend_from_slice(arguments);
        self.succeeds(&argv)
    }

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
