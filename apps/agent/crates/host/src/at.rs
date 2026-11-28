//! `at`: one Incus instance on the Node that `file.ensure` and `account.read` act inside instead of the Node. They reach it
//! through `incus file` alone, never `incus exec`, so nothing in the instance runs: the Incus daemon reads and writes the
//! path itself, with the numeric owner and mode the order names.

use std::sync::LazyLock;

use regex::Regex;
use serde::Deserialize;

use crate::System;

const INCUS: &str = "/usr/bin/incus";
/// The time limit of one `incus file` call; a pushed file can be large.
const SECONDS: u32 = 300;

/// An Incus project name: no wildcard, no separator, nothing to escape in a URL.
static PROJECT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_.-]{0,62}$").expect("a valid pattern"));
/// An instance name as Incus admits it: a host name label.
static INSTANCE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z][A-Za-z0-9-]{0,62}$").expect("a valid pattern"));

/// `{"instance": {"project": "…", "name": "…"}}`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct At {
    instance: Instance,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Instance {
    project: String,
    name: String,
}

/// A numeric owner and mode inside the instance, as `incus file` sets them: names there are the instance's own, which
/// `account.read` with `at` resolves.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Ids {
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    /// Octal, such as `0640`.
    pub(crate) mode: String,
}

impl Ids {
    /// The mode in its four-digit spelling, or `None` outside `0`..`07777`.
    pub(crate) fn mode(&self) -> Option<String> {
        crate::mode(&self.mode).map(|bits| format!("{bits:04o}"))
    }
}

impl At {
    /// Whether the project and instance names are Incus names.
    pub(crate) fn valid(&self) -> bool {
        PROJECT.is_match(&self.instance.project) && INSTANCE.is_match(&self.instance.name)
    }

    /// `incus --project <project> file <args…>`.
    fn argv(&self, args: &[&str]) -> Vec<String> {
        [INCUS, "--project", &self.instance.project, "file"].iter().chain(args).map(|part| (*part).to_owned()).collect()
    }

    /// `<instance><path>`: the path inside the instance as `incus file` names it.
    fn target(&self, path: &str) -> String {
        format!("{}{path}", self.instance.name)
    }

    /// Writes `bytes` to the file at `path`, replacing it, with the owner and mode, from standard input.
    pub(crate) fn push(&self, system: &impl System, path: &str, bytes: &[u8], uid: u32, gid: u32, mode: &str) -> Result<(), String> {
        let (uid, gid) = (uid.to_string(), gid.to_string());
        self.call(system, &["push", "--uid", &uid, "--gid", &gid, "--mode", mode, "-", &self.target(path)], Some(bytes)).map(drop)
    }

    /// Makes the folder at `path` when missing, and sets its owner and mode; its parent must exist.
    pub(crate) fn directory(&self, system: &impl System, path: &str, uid: u32, gid: u32, mode: &str) -> Result<(), String> {
        let (uid, gid) = (uid.to_string(), gid.to_string());
        self.call(system, &["create", "--type", "directory", "--uid", &uid, "--gid", &gid, "--mode", mode, &self.target(path)], None).map(drop)
    }

    /// Removes the path with everything under it; `false` when nothing was there.
    pub(crate) fn delete(&self, system: &impl System, path: &str) -> Result<bool, String> {
        self.found(self.call(system, &["delete", "--force", &self.target(path)], None)).map(|done| done.is_some())
    }

    /// The bytes of the plain file at `path`, or `None` when nothing is there.
    pub(crate) fn pull(&self, system: &impl System, path: &str) -> Result<Option<Vec<u8>>, String> {
        self.found(self.call(system, &["pull", &self.target(path), "-"], None))
    }

    /// A call's standard output, or its standard error when it fails.
    fn call(&self, system: &impl System, args: &[&str], stdin: Option<&[u8]>) -> Result<Vec<u8>, String> {
        let exit = system.exec(SECONDS, &self.argv(args), stdin)?;
        if exit.code == Some(0) {
            Ok(exit.stdout)
        } else {
            Err(String::from_utf8_lossy(&exit.stderr).trim().to_owned())
        }
    }

    /// `None` for the one failure `incus file` answers for a missing path: the client exits 1 for every failure, so its
    /// message is the only sign.
    fn found(&self, result: Result<Vec<u8>, String>) -> Result<Option<Vec<u8>>, String> {
        match result {
            Ok(out) => Ok(Some(out)),
            Err(error) if error.ends_with("file does not exist") => Ok(None),
            Err(error) => Err(format!("{}: {error}", self.instance.name)),
        }
    }
}
