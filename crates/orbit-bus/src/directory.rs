//! The directory on disk: the one thing the bus keeps over a restart. With it a bus that starts while the Hub is away
//! lets every known node in, and it takes no version older than one it held before.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use orbit_bus_proto::directory::{Directory, Stamp, Update, from_bytes, to_bytes};
use orbit_bus_proto::{Refusal, code};

const FILE: &str = "directory";

/// One version of the directory with its stamp.
#[derive(Debug)]
pub(crate) struct Held {
    pub(crate) content: Directory,
    pub(crate) stamp: Stamp,
}

impl Held {
    fn new(content: Directory) -> Self {
        let stamp = content.stamp();
        Self { content, stamp }
    }
}

/// What a new version leads to.
#[derive(Debug)]
pub(crate) enum Next {
    /// The bus holds it already.
    Same,
    /// The changes do not follow what the bus holds.
    Resync,
    /// It counts once it is on disk.
    Take(Arc<Held>),
}

/// What the version `stamp` from `update` means for a bus that holds `current`.
pub(crate) fn next(current: Option<&Held>, stamp: Stamp, update: Update) -> Result<Next, Refusal> {
    let conflict = |why: &str| Refusal::new(code::DIRECTORY_CONFLICT, why);
    if let Some(current) = current {
        if stamp == current.stamp {
            return Ok(Next::Same);
        }
        if stamp.order() < current.stamp.order() {
            let (epoch, version) = current.stamp.order();
            return Err(Refusal::new(
                code::DIRECTORY_STALE,
                format_args!("the bus holds version {version} of epoch {epoch}"),
            ));
        }
        if stamp.order() == current.stamp.order() {
            return Err(conflict("the bus holds this version with other content"));
        }
    }
    match update {
        Update::Snapshot(directory) => {
            let held = Held::new(directory);
            if held.stamp == stamp {
                Ok(Next::Take(Arc::new(held)))
            } else {
                Err(conflict("the directory is not the one its stamp names"))
            }
        }
        Update::Changes(changes) => Ok(current
            .filter(|current| current.stamp == changes.base)
            .map(|current| Held::new(current.content.with(changes)))
            .filter(|held| held.stamp == stamp)
            .map_or(Next::Resync, |held| Next::Take(Arc::new(held)))),
    }
}

/// Where the directory is on disk.
#[derive(Debug, Clone)]
pub(crate) struct Store(PathBuf);

impl Store {
    pub(crate) fn new(state_dir: &Path) -> Self {
        Self(state_dir.join(FILE))
    }

    /// The directory of the last run; none on a new server. A file that cannot be read is an error: without it the bus
    /// could take an older version for a newer one.
    pub(crate) fn load(&self) -> Result<Option<Arc<Held>>, String> {
        let failed = |e: &dyn std::fmt::Display| format!("read {}: {e}", self.0.display());
        let bytes = match std::fs::read(&self.0) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(failed(&error)),
        };
        let (stamp, content): (Stamp, Directory) = from_bytes(&bytes).map_err(|e| failed(&e))?;
        let held = Held::new(content);
        if held.stamp == stamp {
            Ok(Some(Arc::new(held)))
        } else {
            Err(failed(&"its digest does not match"))
        }
    }

    /// Writes the directory. It is on disk, and stays there after a power cut, when this returns.
    pub(crate) fn save(&self, held: &Held) -> Result<(), String> {
        let failed = |e: &dyn std::fmt::Display| format!("write {}: {e}", self.0.display());
        let bytes = to_bytes(&(held.stamp, &held.content)).map_err(|e| failed(&e))?;
        orbit_atomic_file::publish_file(&self.0, &bytes, 0o600).map_err(|e| failed(&e))
    }
}
