use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::Path;
use std::time::Duration;

use rustix::fs::{self as sys, RenameFlags, XattrFlags};
use serde::{Deserialize, Serialize};

use crate::{conditional::object, invalid, Failure, System};

const OWNER: &str = "user.netns_owner";
const TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    path: String,
    owner: String,
    state: State,
    from: Option<Identity>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Present,
    Absent,
}

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    device: u64,
    inode: u64,
}

/// The bound identity of a private executor namespace pin.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NamespacePin {
    path: String,
    owner: String,
    device: u64,
    inode: u64,
}

impl NamespacePin {
    pub(crate) fn owner(&self) -> &str {
        &self.owner
    }

    pub(crate) fn valid(&self) -> bool {
        admitted(&self.path, &self.owner) && self.inode != 0
    }

    pub(crate) fn open(&self, system: &impl System) -> Result<File, Failure> {
        if !self.valid() {
            return Err(invalid("namespace pin"));
        }
        let path = system.path(&self.path);
        let slot = path.parent().ok_or_else(failed)?;
        let parent = slot.parent().ok_or_else(failed)?;
        let uid = system.root_ids().0;
        protected_parent(system, parent, uid)?;
        check_owner(&directory(slot).map_err(|_| conflict())?, &self.owner, uid)?;
        let file = open_file(&path).map_err(|_| conflict())?;
        match observe_file(&file, uid)? {
            Pin::Mounted(identity)
                if (identity.device, identity.inode) == (self.device, self.inode) =>
            {
                Ok(file)
            }
            _ => Err(conflict()),
        }
    }

    pub(crate) fn still(&self, system: &impl System) -> Result<(), Failure> {
        self.open(system).map(|_| ())
    }
}

/// Observed state of a network namespace pin.
#[derive(Debug, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Namespace {
    /// The pin and its private directory are absent.
    Absent,
    /// The private directory holds a Linux network namespace.
    Present {
        /// Device that holds the namespace pin.
        device: u64,
        /// Inode of the pinned network namespace.
        inode: u64,
    },
}

impl From<Identity> for Namespace {
    fn from(identity: Identity) -> Self {
        Self::Present {
            device: identity.device,
            inode: identity.inode,
        }
    }
}

/// Converges one privately owned network namespace pin, with exact identity guarding when requested.
///
/// # Errors
///
/// Invalid input, an unowned or changed slot, or a failed namespace read, creation or removal.
pub fn netns_ensure(system: &impl System, input: &serde_json::Value) -> Result<Namespace, Failure> {
    let Input {
        path,
        owner,
        state,
        from,
    } = object(input)?;
    if !admitted(&path, &owner) {
        return Err(invalid("namespace path or owner"));
    }
    let file = system.path(&path);
    let slot = file.parent().ok_or_else(failed)?;
    let parent = slot.parent().ok_or_else(failed)?;
    let leaf = file.file_name().ok_or_else(failed)?;
    let slot_name = slot.file_name().ok_or_else(failed)?;
    let uid = system.root_ids().0;

    // Writers synchronize on the protected parent without leaving a lock file behind.
    let parent_fd = protected_parent(system, parent, uid)?;
    let _lock = ParentLock::acquire(&parent_fd)?;

    let existing = match directory(slot) {
        Ok(directory) => Some(directory),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(_) => return Err(conflict()),
    };
    let slot_fd = match (existing, &state, &from) {
        (Some(existing), _, _) => existing,
        (None, State::Absent, _) => return Ok(Namespace::Absent),
        (None, State::Present, Some(_)) => return Err(conflict()),
        (None, State::Present, None) => install_slot(parent, &parent_fd, slot_name, &owner)?,
    };
    check_owner(&slot_fd, &owner, uid)?;
    if fs::read_dir(slot)
        .map_err(|_| failed())?
        .any(|entry| entry.map_or(true, |entry| entry.file_name() != leaf))
    {
        return Err(conflict());
    }
    let observed = observe(&file, uid)?;
    if let (Some(expected), Pin::Mounted(actual)) = (&from, &observed) {
        if expected != actual {
            return Err(conflict());
        }
    }

    match (state, observed) {
        (State::Present, Pin::Mounted(identity)) => Ok(identity.into()),
        (State::Present, _) if from.is_some() => Err(conflict()),
        (State::Present, pin) => {
            if matches!(pin, Pin::Missing) {
                File::options()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&file)
                    .map_err(|_| failed())?;
            }
            let target = format!("--net={}", file.to_str().ok_or_else(failed)?);
            let _ = system.run_clean(
                TIMEOUT,
                &["/usr/bin/unshare", &target, "/usr/bin/true"].map(str::to_owned),
            );
            match observe(&file, uid)? {
                Pin::Mounted(identity) => Ok(identity.into()),
                _ => Err(failed()),
            }
        }
        (State::Absent, pin) => {
            if matches!(pin, Pin::Mounted(_)) {
                let target = file.to_str().ok_or_else(failed)?;
                let _ = system.run_clean(
                    TIMEOUT,
                    &["/usr/bin/umount", "--no-canonicalize", "--", target].map(str::to_owned),
                );
            }
            match observe(&file, uid)? {
                Pin::Mounted(_) => return Err(failed()),
                Pin::Empty => fs::remove_file(&file).map_err(|_| failed())?,
                Pin::Missing => {}
            }
            fs::remove_dir(slot).map_err(|_| failed())?;
            parent_fd.sync_all().map_err(|_| failed())?;
            Ok(Namespace::Absent)
        }
    }
}

struct ParentLock<'a>(&'a File);

impl<'a> ParentLock<'a> {
    fn acquire(parent: &'a File) -> Result<Self, Failure> {
        parent
            .try_lock()
            .map_err(|_| Failure::new("netns.busy", "namespace parent is locked"))?;
        Ok(Self(parent))
    }
}

impl Drop for ParentLock<'_> {
    fn drop(&mut self) {
        // A concurrent fork can keep this open file description alive after our close.
        let _ = self.0.unlock();
    }
}

fn admitted(path: &str, owner: &str) -> bool {
    path.len() <= 512
        && path.starts_with('/')
        && path.split('/').skip(1).count() >= 3
        && path.split('/').skip(1).all(valid_component)
        && owner.len() == 64
        && owner
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn protected_parent(system: &impl System, parent: &Path, uid: u32) -> Result<File, Failure> {
    let mut ancestors: Vec<_> = parent
        .ancestors()
        .take_while(|path| *path != system.root())
        .collect();
    ancestors.reverse();
    let mut parent_fd = None;
    for ancestor in ancestors {
        let directory = directory(ancestor).map_err(|_| conflict())?;
        let meta = directory.metadata().map_err(|_| failed())?;
        if meta.uid() != uid || meta.mode() & 0o022 != 0 {
            return Err(conflict());
        }
        parent_fd = Some(directory);
    }
    parent_fd.ok_or_else(failed)
}

fn valid_component(component: &str) -> bool {
    component.len() <= 64
        && component
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && component
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

fn directory(path: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}

fn install_slot(
    parent: &Path,
    parent_fd: &File,
    name: &std::ffi::OsStr,
    owner: &str,
) -> Result<File, Failure> {
    let staged = tempfile::Builder::new()
        .prefix(".netns-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)
        .map_err(|_| failed())?;
    let slot = directory(staged.path()).map_err(|_| failed())?;
    slot.set_permissions(fs::Permissions::from_mode(0o700))
        .map_err(|_| failed())?;
    sys::fsetxattr(&slot, OWNER, owner.as_bytes(), XattrFlags::CREATE).map_err(|_| failed())?;
    slot.sync_all().map_err(|_| failed())?;
    let temporary_name = staged.path().file_name().ok_or_else(failed)?;
    sys::renameat_with(
        parent_fd,
        temporary_name,
        parent_fd,
        name,
        RenameFlags::NOREPLACE,
    )
    .map_err(|error| {
        if error == rustix::io::Errno::EXIST {
            conflict()
        } else {
            failed()
        }
    })?;
    parent_fd.sync_all().map_err(|_| failed())?;
    Ok(slot)
}

fn check_owner(slot: &File, owner: &str, uid: u32) -> Result<(), Failure> {
    let meta = slot.metadata().map_err(|_| failed())?;
    let mut value = [0; 64];
    if meta.uid() != uid
        || meta.mode() & 0o7777 != 0o700
        || sys::fgetxattr(slot, OWNER, &mut value[..]) != Ok(value.len())
        || value != owner.as_bytes()
    {
        return Err(conflict());
    }
    Ok(())
}

enum Pin {
    Missing,
    Empty,
    Mounted(Identity),
}

fn open_file(path: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

fn observe(path: &Path, uid: u32) -> Result<Pin, Failure> {
    match open_file(path) {
        Ok(file) => observe_file(&file, uid),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Pin::Missing),
        Err(_) => Err(conflict()),
    }
}

fn observe_file(file: &File, uid: u32) -> Result<Pin, Failure> {
    let meta = file.metadata().map_err(|_| failed())?;
    let filesystem = sys::fstatfs(file).map_err(|_| failed())?;
    if filesystem.f_type == 0x6e73_6673 {
        // SAFETY: NS_GET_NSTYPE reads the type of the namespace held by this open file and takes no argument.
        if unsafe { libc::ioctl(file.as_raw_fd(), libc::NS_GET_NSTYPE) } != libc::CLONE_NEWNET {
            return Err(conflict());
        }
        return Ok(Pin::Mounted(Identity {
            device: meta.dev(),
            inode: meta.ino(),
        }));
    }
    if !meta.is_file()
        || meta.uid() != uid
        || meta.mode() & 0o7777 != 0o600
        || meta.nlink() != 1
        || meta.len() != 0
    {
        return Err(conflict());
    }
    Ok(Pin::Empty)
}

fn conflict() -> Failure {
    Failure::new(
        "netns.conflict",
        "namespace slot or pin belongs to another identity",
    )
}

fn failed() -> Failure {
    Failure::new("netns.ensure_failed", "cannot converge the namespace pin")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn releases_the_parent_lock_while_an_inherited_descriptor_is_open() {
        let path = tempfile::tempdir().expect("private parent");
        let contender = directory(path.path()).expect("independent descriptor");
        let _inherited = {
            let parent = directory(path.path()).expect("namespace parent");
            let _lock = ParentLock::acquire(&parent).expect("parent lock");
            assert!(matches!(
                contender.try_lock(),
                Err(fs::TryLockError::WouldBlock)
            ));
            // A duplicate refers to the same open file description as a forked child's descriptor.
            parent.try_clone().expect("duplicate descriptor")
        };
        contender
            .try_lock()
            .expect("the next namespace order can take the lock");
    }
}
