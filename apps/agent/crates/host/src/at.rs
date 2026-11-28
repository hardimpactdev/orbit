//! `at`: one Incus instance on the Node that `file.ensure` and `account.read` act inside instead of the Node. They reach it
//! through `incus file` alone, never `incus exec`, so nothing in the instance runs: the Incus daemon reads and writes the
//! path itself, with the numeric owner and mode the order names.

use std::os::unix::fs::DirBuilderExt as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::LazyLock;

use regex::Regex;
use serde::Deserialize;

use crate::{sha256, System};

const INCUS: &str = "/usr/bin/incus";
/// The time limit of one `incus file` call; a pushed file can be large.
const SECONDS: u32 = 300;
/// Where a pulled copy is read on the Node, in a private folder of its own that is removed again.
const SCRATCH: &str = "/tmp";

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
    /// The permission bits, or `None` outside `0`..`07777`.
    pub(crate) fn bits(&self) -> Option<u32> {
        crate::mode(&self.mode)
    }
}

/// What a plain file inside the instance holds: the digest of its bytes, its owner and its permission bits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Held {
    pub(crate) sha256: String,
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    pub(crate) mode: u32,
}

/// What is at a path inside the instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    File,
    Folder,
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
    pub(crate) fn push(&self, system: &impl System, path: &str, bytes: &[u8], uid: u32, gid: u32, mode: u32) -> Result<(), String> {
        let (uid, gid, mode) = (uid.to_string(), gid.to_string(), format!("{mode:04o}"));
        self.call(system, &["push", "--uid", &uid, "--gid", &gid, "--mode", &mode, "-", &self.target(path)], Some(bytes)).map(drop)
    }

    /// Makes the folder at `path` with the owner and mode; its parent must exist.
    pub(crate) fn directory(&self, system: &impl System, path: &str, uid: u32, gid: u32, mode: u32) -> Result<(), String> {
        let (uid, gid, mode) = (uid.to_string(), gid.to_string(), format!("{mode:04o}"));
        self.call(system, &["create", "--type", "directory", "--uid", &uid, "--gid", &gid, "--mode", &mode, &self.target(path)], None).map(drop)
    }

    /// Removes the path with everything under it; `false` when nothing was there.
    pub(crate) fn delete(&self, system: &impl System, path: &str) -> Result<bool, String> {
        self.found(self.call(system, &["delete", "--force", &self.target(path)], None)).map(|done| done.is_some())
    }

    /// The bytes of the plain file at `path`, or `None` when nothing is there.
    pub(crate) fn pull(&self, system: &impl System, path: &str) -> Result<Option<Vec<u8>>, String> {
        self.found(self.call(system, &["pull", &self.target(path), "-"], None))
    }

    /// The plain file at `path` as `incus file pull --archive` keeps it, with its owner and mode, in a private folder on the
    /// Node that is removed again; `None` when nothing is there. Anything but a plain file fails.
    pub(crate) fn held(&self, system: &impl System, path: &str) -> Result<Option<Held>, String> {
        let scratch = Scratch::new(system)?;
        let copy = scratch.0.join("held");
        if self.found(self.call(system, &["pull", "--archive", &self.target(path), &copy.display().to_string()], None))?.is_none() {
            return Ok(None);
        }
        if !std::fs::symlink_metadata(&copy).map_err(|error| error.to_string())?.file_type().is_file() {
            return Err(format!("{path} is not a plain file"));
        }
        let (uid, gid, mode) = system.owner_of(&copy)?;
        let bytes = std::fs::read(&copy).map_err(|error| error.to_string())?;
        Ok(Some(Held { sha256: sha256(&bytes), uid, gid, mode }))
    }

    /// Whether `path` is a file or a folder, or `None` when nothing is there. `incus file pull` of a folder without
    /// `--recursive` fails with its own message after the daemon named the path a folder: that message is the only sign.
    pub(crate) fn kind(&self, system: &impl System, path: &str) -> Result<Option<Kind>, String> {
        match self.call(system, &["pull", &self.target(path), "-"], None) {
            Err(error) if error.ends_with("is required when pulling directories") => Ok(Some(Kind::Folder)),
            other => self.found(other).map(|held| held.map(|_| Kind::File)),
        }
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

/// A folder only root can enter, removed with what it holds when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(system: &impl System) -> Result<Self, String> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |since| since.subsec_nanos());
        let path = system.path(&format!("{SCRATCH}/incus-file-{}-{}-{nanos}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        std::fs::DirBuilder::new().mode(0o700).create(&path).map_err(|error| format!("{}: {error}", path.display()))?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
