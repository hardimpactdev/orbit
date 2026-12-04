//! Observe and change one directory by its admitted device and inode.

use std::ffi::OsStr;
use std::os::fd::OwnedFd;
use std::path::{Component, Path};

use rustix::fs::{AtFlags, FileType, Mode, OFlags, RenameFlags};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Failure, System, bounded, invalid, parse};

/// The device and inode of one observed directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DirectoryIdentity {
    pub(crate) device: u64,
    pub(crate) inode: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Read {
    path: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    path: String,
    parent_identity: Option<DirectoryIdentity>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Retire {
    source: String,
    destination: String,
    identity: DirectoryIdentity,
    destination_parent: Option<DirectoryIdentity>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Discard {
    path: String,
    staging: String,
    identity: DirectoryIdentity,
}

/// Observed directory identity or absence under the admitted parent.
#[derive(Debug, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
#[non_exhaustive]
pub enum DirectoryRead {
    /// The parent exists and has no such entry.
    Absent,
    /// The directory and its filesystem identity.
    Present {
        /// Identity to bind to future moves or discards.
        identity: DirectoryIdentity,
    },
}

/// Read a plain directory's device and inode without following links.
///
/// # Errors
/// Refuses invalid paths, symlink ancestors, or a nondirectory entry.
pub fn directory_read(system: &impl System, raw: &Value) -> Result<DirectoryRead, Failure> {
    let order: Read = parse(raw)?;
    let (parent, name) = parent(system, &order.path)?;
    Ok(match identity(&parent, name)? {
        Some(identity) => DirectoryRead::Present { identity },
        None => DirectoryRead::Absent,
    })
}

/// Create a vacant directory with mode 0700 owned by the executor and return its identity.
///
/// # Errors
/// Refuses an occupied path, invalid paths, and symlink ancestors.
pub fn directory_create_private(
    system: &impl System,
    raw: &Value,
) -> Result<DirectoryIdentity, Failure> {
    let order: Create = parse(raw)?;
    let (parent, name) = parent(system, &order.path)?;
    let uid = rustix::process::geteuid().as_raw();
    let parent_stat = rustix::fs::fstat(&parent).map_err(failed)?;
    let observed = DirectoryIdentity {
        device: parent_stat.st_dev,
        inode: parent_stat.st_ino,
    };
    if !order.parent_identity.map_or_else(
        || {
            parent_stat.st_uid == uid
                && (parent_stat.st_mode & 0o022 == 0 || parent_stat.st_mode & 0o1000 != 0)
        },
        |expected| expected == observed,
    ) {
        return Err(conflict());
    }
    rustix::fs::mkdirat(&parent, name, Mode::from_raw_mode(0o700)).map_err(failed)?;
    let directory = open_dir(&parent, name).map_err(failed)?;
    let stat = rustix::fs::fstat(&directory).map_err(failed)?;
    if stat.st_uid != uid || stat.st_mode & 0o7777 != 0o700 {
        return Err(conflict());
    }
    let created = DirectoryIdentity {
        device: stat.st_dev,
        inode: stat.st_ino,
    };
    if identity(&parent, name)? != Some(created) {
        return Err(conflict());
    }
    rustix::fs::fsync(&parent).map_err(failed)?;
    Ok(created)
}

/// Atomically retire one directory to an absent sibling or a name in an observed private directory beside it.
///
/// # Errors
/// Refuses invalid paths, an occupied destination, or a changed directory identity.
pub fn directory_retire(system: &impl System, raw: &Value) -> Result<u32, Failure> {
    let order: Retire = parse(raw)?;
    let (source_parent, source) = parent(system, &order.source)?;
    if let Some(expected) = order.destination_parent {
        let path = Path::new(&order.destination);
        let target_path = path
            .parent()
            .and_then(Path::to_str)
            .ok_or_else(|| invalid("destination parent"))?;
        let target_name = sibling(&order.source, target_path)?;
        let target = open_dir(&source_parent, target_name).map_err(failed)?;
        let stat = rustix::fs::fstat(&target).map_err(failed)?;
        if expected
            != (DirectoryIdentity {
                device: stat.st_dev,
                inode: stat.st_ino,
            })
            || stat.st_mode & 0o7777 != 0o700
            || stat.st_uid != rustix::process::geteuid().as_raw()
        {
            return Err(conflict());
        }
        let destination = path
            .file_name()
            .filter(|_| bounded(&order.destination))
            .ok_or_else(|| invalid("destination name"))?;
        return claim(&source_parent, source, &target, destination, order.identity);
    }
    let destination = sibling(&order.source, &order.destination)?;
    claim(
        &source_parent,
        source,
        &source_parent,
        destination,
        order.identity,
    )
}

/// Remove a directory with a previously observed identity through a private sibling stage.
///
/// # Errors
/// Refuses mismatched directory identities and stages that are public or hold unrelated entries.
pub fn directory_discard(system: &impl System, raw: &Value) -> Result<u32, Failure> {
    let order: Discard = parse(raw)?;
    let (parent, source) = parent(system, &order.path)?;
    let staging = sibling(&order.path, &order.staging)?;
    let found = identity(&parent, source)?;
    let existing_stage = identity(&parent, staging)?;
    if found.is_none() && existing_stage.is_none() {
        return Ok(0);
    }
    if found.is_some_and(|id| id != order.identity) {
        return Err(conflict());
    }
    if existing_stage.is_none() {
        rustix::fs::mkdirat(&parent, staging, Mode::from_raw_mode(0o700)).map_err(failed)?;
    }
    let stage = open_dir(&parent, staging).map_err(failed)?;
    let stat = rustix::fs::fstat(&stage).map_err(failed)?;
    if stat.st_uid != rustix::process::geteuid().as_raw() || stat.st_mode & 0o7777 != 0o700 {
        return Err(Failure::new(
            "directory.conflict",
            "the staging directory is not private",
        ));
    }
    let tree = OsStr::new("tree");
    for item in rustix::fs::Dir::read_from(&stage).map_err(failed)? {
        if !matches!(
            item.map_err(failed)?.file_name().to_bytes(),
            b"." | b".." | b"tree"
        ) {
            return Err(conflict());
        }
    }
    if found.is_some() || identity(&stage, tree)?.is_some() {
        claim(&parent, source, &stage, tree, order.identity)?;
        erase_tree(&stage, tree, mount(&stage)?)?;
    }
    rustix::fs::unlinkat(&parent, staging, AtFlags::REMOVEDIR).map_err(failed)?;
    rustix::fs::fsync(&parent).map_err(failed)?;
    Ok(1)
}

fn sibling<'a>(source: &str, other: &'a str) -> Result<&'a OsStr, Failure> {
    if !bounded(other) || source == other || Path::new(source).parent() != Path::new(other).parent()
    {
        return Err(invalid("expected distinct siblings"));
    }
    Path::new(other)
        .file_name()
        .ok_or_else(|| invalid("directory name"))
}

fn parent<'a>(system: &impl System, input: &'a str) -> Result<(OwnedFd, &'a OsStr), Failure> {
    if !bounded(input) {
        return Err(invalid("directory path"));
    }
    let path = Path::new(input);
    let name = path.file_name().ok_or_else(|| invalid("directory name"))?;
    let opened = rustix::fs::open(
        system.root(),
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(failed)?;
    let parent = path
        .parent()
        .ok_or_else(|| invalid("directory parent"))?
        .components()
        .filter_map(|part| match part {
            Component::Normal(name) => Some(name),
            _ => None,
        })
        .try_fold(opened, |fd, name| open_dir(&fd, name).map_err(failed))?;
    Ok((parent, name))
}

fn open_dir(parent: &OwnedFd, name: &OsStr) -> Result<OwnedFd, Errno> {
    rustix::fs::openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
}

fn identity(parent: &OwnedFd, name: &OsStr) -> Result<Option<DirectoryIdentity>, Failure> {
    match rustix::fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) if FileType::from_raw_mode(stat.st_mode).is_dir() => Ok(Some(DirectoryIdentity {
            device: stat.st_dev,
            inode: stat.st_ino,
        })),
        Ok(_) => Err(conflict()),
        Err(Errno::NOENT) => Ok(None),
        Err(error) => Err(failed(error)),
    }
}

fn claim(
    parent: &OwnedFd,
    source: &OsStr,
    target: &OwnedFd,
    destination: &OsStr,
    expected: DirectoryIdentity,
) -> Result<u32, Failure> {
    let changes = match (identity(parent, source)?, identity(target, destination)?) {
        (None, Some(found)) if found == expected => 0,
        (Some(found), None) if found == expected => 1,
        _ => return Err(conflict()),
    };
    if changes == 1 {
        rustix::fs::renameat_with(parent, source, target, destination, RenameFlags::NOREPLACE)
            .map_err(failed)?;
        if identity(target, destination).ok() != Some(Some(expected)) {
            let _ = rustix::fs::renameat_with(
                target,
                destination,
                parent,
                source,
                RenameFlags::NOREPLACE,
            );
            return Err(conflict());
        }
    }
    rustix::fs::fsync(target).map_err(failed)?;
    rustix::fs::fsync(parent).map_err(failed)?;
    Ok(changes)
}

fn mount(dir: &OwnedFd) -> Result<u64, Failure> {
    let value = rustix::fs::statx(dir, "", AtFlags::EMPTY_PATH, rustix::fs::StatxFlags::MNT_ID)
        .map_err(failed)?;
    if value.stx_mask & rustix::fs::StatxFlags::MNT_ID.bits() == 0 {
        return Err(conflict());
    }
    Ok(value.stx_mnt_id)
}

fn erase_tree(parent: &OwnedFd, name: &OsStr, expected_mount: u64) -> Result<(), Failure> {
    use std::os::unix::ffi::OsStrExt as _;

    let dir = open_dir(parent, name).map_err(failed)?;
    if mount(&dir)? != expected_mount {
        return Err(conflict());
    }
    for item in rustix::fs::Dir::read_from(&dir).map_err(failed)? {
        let item = item.map_err(failed)?;
        let name = item.file_name().to_bytes();
        if matches!(name, b"." | b"..") {
            continue;
        }
        let name = OsStr::from_bytes(name);
        let stat = rustix::fs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW).map_err(failed)?;
        if FileType::from_raw_mode(stat.st_mode).is_dir() {
            erase_tree(&dir, name, expected_mount)?;
        } else {
            rustix::fs::unlinkat(&dir, name, AtFlags::empty()).map_err(failed)?;
        }
    }
    rustix::fs::unlinkat(parent, name, AtFlags::REMOVEDIR).map_err(failed)
}

fn conflict() -> Failure {
    Failure::new(
        "directory.conflict",
        "the named directory identity, destination or mount changed",
    )
}

fn failed(error: Errno) -> Failure {
    Failure::new("directory.failed", error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NodeSystem;
    use serde_json::json;
    use std::os::unix::fs::DirBuilderExt as _;
    use std::{fs, path::PathBuf};

    fn prepare() -> (tempfile::TempDir, NodeSystem, PathBuf, Value) {
        let fixture = tempfile::tempdir().expect("fixture");
        let system = NodeSystem::new(fixture.path());
        let directory = fixture.path().join("checkout");
        fs::create_dir(&directory).expect("checkout");
        fs::write(directory.join("marker"), "fixture").expect("marker");
        let result = directory_read(&system, &json!({"path": directory})).expect("read");
        let observed = serde_json::to_value(result).expect("identity");
        (fixture, system, directory, observed["identity"].clone())
    }

    #[test]
    fn creates_private_stage_and_returns_the_cleanup_identity() {
        use std::os::unix::fs::PermissionsExt as _;

        let fixture = tempfile::tempdir().expect("fixture");
        fs::set_permissions(fixture.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let system = NodeSystem::new(fixture.path());
        let path = fixture.path().join("archive-stage");
        let staging = fixture.path().join("discard-stage");
        let input = json!({"path": path});
        let identity = directory_create_private(&system, &input).expect("create stage");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert!(directory_create_private(&system, &input).is_err());
        let cleanup = json!({"path": path, "staging": staging, "identity": identity});
        assert_eq!(directory_discard(&system, &cleanup), Ok(1));
        assert!(!path.exists() && !staging.exists());
        fs::set_permissions(fixture.path(), fs::Permissions::from_mode(0o777)).unwrap();
        assert_eq!(
            directory_create_private(&system, &input).unwrap_err().code,
            "directory.conflict"
        );
        fs::set_permissions(fixture.path(), fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn retires_only_the_observed_inode_to_a_vacant_sibling() {
        let (fixture, system, directory, identity) = prepare();
        let retired = fixture.path().join("retired");
        fs::create_dir(&retired).expect("occupied sibling");
        let order = json!({"source": directory, "destination": retired, "identity": identity});

        assert_eq!(
            directory_retire(&system, &order).unwrap_err().code,
            "directory.conflict"
        );
        assert!(directory.join("marker").is_file());
        fs::remove_dir(&retired).expect("vacant");

        assert_eq!(directory_retire(&system, &order), Ok(1));
        assert_eq!(directory_retire(&system, &order), Ok(0));
        assert!(!directory.exists());
        assert_eq!(
            serde_json::to_value(directory_read(&system, &json!({"path": retired})).expect("read"))
                .expect("identity")["identity"],
            identity,
        );
    }

    #[test]
    fn retires_into_the_bound_private_directory_beside_the_source() {
        let (fixture, system, directory, identity) = prepare();
        let retained = fixture.path().join("retained");
        let parent =
            directory_read(&system, &json!({"path": fixture.path()})).expect("read parent");
        let parent = serde_json::to_value(parent).expect("parent identity");
        let mut create = json!({"path": retained, "parent_identity": parent["identity"]});
        create["parent_identity"]["inode"] = json!(0);
        assert_eq!(
            directory_create_private(&system, &create).unwrap_err().code,
            "directory.conflict"
        );
        create["parent_identity"] = parent["identity"].clone();
        let root = directory_create_private(&system, &create).expect("create retained directory");
        let destination = retained.join("checkout");
        let mut order = json!({"source": directory, "destination": destination, "identity": identity, "destination_parent": root});
        order["destination_parent"]["inode"] = json!(0);
        assert_eq!(
            directory_retire(&system, &order).unwrap_err().code,
            "directory.conflict"
        );
        assert!(directory.join("marker").is_file());
        order["destination_parent"] = json!(root);
        assert_eq!(directory_retire(&system, &order), Ok(1));
        assert_eq!(directory_retire(&system, &order), Ok(0));
        assert!(destination.join("marker").is_file());
        assert!(!directory.exists());
    }

    #[test]
    fn discard_does_not_remove_a_replacement_and_recovery_clears_the_owned_stage() {
        let (fixture, system, directory, identity) = prepare();
        let staging = fixture.path().join("staging");
        let moved = fixture.path().join("replacement-original");
        fs::rename(&directory, &moved).expect("move original");
        fs::create_dir(&directory).expect("replacement");
        let order = json!({"path": directory, "staging": staging, "identity": identity});
        assert_eq!(
            directory_discard(&system, &order).unwrap_err().code,
            "directory.conflict"
        );
        assert!(directory.is_dir());
        assert!(!staging.exists());

        fs::remove_dir(&directory).expect("remove replacement");
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700).create(&staging).expect("owned stage");
        fs::rename(&moved, staging.join("tree")).expect("simulate already claimed");
        assert_eq!(directory_discard(&system, &order), Ok(1));
        assert_eq!(directory_discard(&system, &order), Ok(0));
        assert!(!staging.exists());
    }
}
