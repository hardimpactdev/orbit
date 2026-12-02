//! Publish one prepared directory at a vacant name.

use std::{fs, io, os::unix::fs::MetadataExt as _, path::Path};

use orbit_executor_core::order::VerifiedOrder;
use rustix::{
    fs::{renameat_with, RenameFlags},
    io::Errno,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    bounded,
    conditional::{conflict, object, Entry},
    invalid, Failure, System,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    source: String,
    path: String,
    uid: u32,
    gid: u32,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
struct Identity {
    device: u64,
    inode: u64,
    uid: u32,
    gid: u32,
}

impl From<&fs::Metadata> for Identity {
    fn from(meta: &fs::Metadata) -> Self {
        Self {
            device: meta.dev(),
            inode: meta.ino(),
            uid: meta.uid(),
            gid: meta.gid(),
        }
    }
}

fn directory(path: &Path) -> Result<Option<Identity>, Failure> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(Some(Identity::from(&meta))),
        Ok(_) => Err(conflict()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(failed()),
    }
}

fn failed() -> Failure {
    Failure::new(
        "directory.publish_failed",
        "the directory publication could not be verified",
    )
}

/// Moves the checked directory without replacing a destination entry. The journal binds recovery to the
/// directory that was at the source before the rename.
///
/// # Errors
///
/// Invalid input, a conflicting entry, or a failed directory or journal operation.
pub fn publish_directory(
    system: &impl System,
    order: &VerifiedOrder,
    note: &dyn Fn(&Value) -> Result<(), String>,
) -> Result<u32, Failure> {
    publish(system, order.input(), order.note(), note)
}

pub(super) fn publish(
    system: &impl System,
    input: &Value,
    recorded: Option<&Value>,
    note: &dyn Fn(&Value) -> Result<(), String>,
) -> Result<u32, Failure> {
    let Input {
        source,
        path,
        uid,
        gid,
    } = object(input)?;
    if !bounded(&source)
        || !bounded(&path)
        || source == path
        || Path::new(&path).starts_with(&source)
        || Path::new(&source).starts_with(&path)
    {
        return Err(invalid("distinct directory names"));
    }
    let from = Entry::open(system, &source).map_err(|_| failed())?;
    let to = Entry::open(system, &path).map_err(|_| failed())?;
    let from_parent = from.folder.metadata().map_err(|_| failed())?;
    let to_parent = to.folder.metadata().map_err(|_| failed())?;
    let same_parent = Identity::from(&from_parent) == Identity::from(&to_parent);
    from.folder.try_lock().map_err(|_| failed())?;
    if !same_parent {
        to.folder.try_lock().map_err(|_| failed())?;
    }
    let live_source = directory(&from.path)?;
    let live_destination = directory(&to.path)?;
    let owned = |identity: &Identity| (identity.uid, identity.gid) == (uid, gid);
    let identity: Identity = if let Some(recorded) = recorded {
        serde_json::from_value(recorded.clone()).map_err(|_| failed())?
    } else {
        let identity = live_source.filter(owned).ok_or_else(conflict)?;
        if live_destination.is_some() {
            return Err(conflict());
        }
        note(&serde_json::to_value(identity).map_err(|_| failed())?).map_err(|_| failed())?;
        identity
    };

    let sync_parents = || -> Result<(), Failure> {
        to.folder.sync_all().map_err(|_| failed())?;
        if !same_parent {
            from.folder.sync_all().map_err(|_| failed())?;
        }
        Ok(())
    };
    if owned(&identity) && live_source.is_none() && live_destination == Some(identity) {
        sync_parents()?;
        return Ok(0);
    }
    if !owned(&identity) || live_destination.is_some() || directory(&from.path)? != Some(identity) {
        return Err(conflict());
    }
    let source_name = from.path.file_name().ok_or_else(failed)?;
    let destination_name = to.path.file_name().ok_or_else(failed)?;
    match renameat_with(
        &from.folder,
        source_name,
        &to.folder,
        destination_name,
        RenameFlags::NOREPLACE,
    ) {
        Ok(()) => {}
        Err(Errno::EXIST | Errno::NOENT) => return Err(conflict()),
        Err(_) => return Err(failed()),
    }
    sync_parents()?;
    if directory(&from.path)?.is_some() || directory(&to.path)? != Some(identity) {
        return Err(conflict());
    }
    Ok(1)
}
