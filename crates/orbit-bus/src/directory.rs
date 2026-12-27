//! The directory the bus decides with. It is in memory only: a bus that starts has none until the Hub gives it one.

use std::sync::Arc;

use orbit_bus_proto::directory::{Directory, Stamp, Update};
use orbit_bus_proto::{Id, Refusal, code};

/// One version of the directory with its stamp.
#[derive(Debug, Clone)]
pub(crate) struct Held {
    pub(crate) content: Directory,
    pub(crate) stamp: Stamp,
    /// The session of the Hub that gave it.
    hub: Id,
}

/// What a new version leads to.
#[derive(Debug)]
pub(crate) enum Next {
    /// The changes do not follow what the bus holds.
    Resync,
    /// It counts from now on. It may be the one the bus holds.
    Take(Arc<Held>),
}

/// What the version `stamp` from `update`, which the Hub's session `hub` gives, means for a bus that holds `current`.
///
/// Versions order what one run of the Hub sends. Another run may count anew, such as after its database was restored, so
/// its whole directory replaces any other.
pub(crate) fn next(
    current: Option<&Held>,
    hub: Id,
    stamp: Stamp,
    update: Update,
) -> Result<Next, Refusal> {
    let conflict = |why: &str| Refusal::new(code::DIRECTORY_CONFLICT, why);
    if let Some(current) = current {
        if stamp == current.stamp {
            let same = Held {
                hub,
                ..current.clone()
            };
            return Ok(Next::Take(Arc::new(same)));
        }
        if hub == current.hub && stamp.version < current.stamp.version {
            let version = current.stamp.version;
            return Err(Refusal::new(
                code::DIRECTORY_STALE,
                format_args!("the bus holds version {version}"),
            ));
        }
        if hub == current.hub && stamp.version == current.stamp.version {
            return Err(conflict("the bus holds this version with other content"));
        }
    }
    let content = match update {
        Update::Snapshot(directory) => directory,
        Update::Changes(changes) => match current.filter(|held| held.stamp == changes.base) {
            Some(current) => current.content.with(changes),
            None => return Ok(Next::Resync),
        },
    };
    if content.stamp() != stamp {
        return Err(conflict("the directory is not the one its stamp names"));
    }
    Ok(Next::Take(Arc::new(Held {
        content,
        stamp,
        hub,
    })))
}
