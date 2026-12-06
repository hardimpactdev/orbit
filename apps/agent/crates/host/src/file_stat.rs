use std::fs::File;
use std::os::fd::AsFd as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

use rustix::fs::{FileType, Mode, OFlags, fstat, openat};
use serde::{Deserialize, Serialize};

use crate::{Failure, System, bounded, invalid, parse};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    path: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RevisionInput {
    path: String,
    revision: bool,
    #[serde(default)]
    permissions: bool,
    #[serde(default)]
    metadata: bool,
}

/// The identity and revision of a single filesystem entry.
#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GuestRevision {
    /// Host filesystem device.
    pub device: u64,
    /// Host inode number.
    pub inode: u64,
    /// Inode change time, in Unix seconds.
    pub ctime_unix_seconds: i64,
    /// Nanosecond remainder of the change time.
    pub ctime_nanoseconds: u32,
}

impl GuestRevision {
    pub(crate) fn from_stat(stat: &rustix::fs::Stat) -> Option<Self> {
        Some(Self {
            device: stat.st_dev,
            inode: stat.st_ino,
            ctime_unix_seconds: stat.st_ctime,
            ctime_nanoseconds: u32::try_from(stat.st_ctime_nsec).ok()?,
        })
    }
}

/// The modification time of one regular file, in UTC Unix seconds.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
#[non_exhaustive]
pub enum FileStat {
    /// The opened parent has no entry at this name.
    Absent,
    /// A regular file exists at this name.
    Present {
        /// Whole seconds since the Unix epoch, independent of the Node timezone.
        mtime_unix_seconds: i64,
    },
    /// One verified guest entry, described by lstat without reading its contents.
    Revision {
        /// Linux filesystem entry type, such as file, directory or symlink.
        kind: &'static str,
        /// Whole seconds of the inode's change time since the Unix epoch.
        ctime_unix_seconds: i64,
        /// Nanosecond remainder of the change time.
        ctime_nanoseconds: u32,
        /// Size reported by lstat, without following a final link.
        size: u64,
        /// Owner, mode and ACL presence, only when requested.
        #[serde(skip_serializing_if = "Option::is_none")]
        permissions: Option<GuestPermissions>,
        /// Identity, ownership and mode, only when requested.
        #[serde(skip_serializing_if = "Option::is_none")]
        metadata: Option<GuestMetadata>,
    },
}

/// Numeric metadata for one entry, including final links and special files.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct GuestMetadata {
    /// The revision accepted by a guarded metadata write.
    pub revision: GuestRevision,
    /// Numeric guest user ID.
    pub uid: u32,
    /// Numeric guest group ID.
    pub gid: u32,
    /// Mode bits, in octal.
    pub mode: String,
    /// Link count.
    pub links: u64,
}

/// A guest file or folder's access metadata, without its bytes.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct GuestPermissions {
    /// Owner translated into the guest's account namespace.
    pub uid: u32,
    /// Group translated into the guest's account namespace.
    pub gid: u32,
    /// Permission and special bits, in octal.
    pub mode: String,
    /// The entry carries an access ACL.
    pub access_acl: bool,
    /// The entry carries an inherited default ACL.
    pub default_acl: bool,
}

/// Read metadata only. Absence requires a successful lookup in an opened parent directory.
///
/// # Errors
///
/// Refuses invalid paths, unavailable parents, special files and final symlinks.
pub fn file_stat(system: &impl System, input: &serde_json::Value) -> Result<FileStat, Failure> {
    let (input, at) = crate::at::take(input)?;
    if let Some(at) = at {
        let RevisionInput {
            path,
            revision,
            permissions,
            metadata,
        } = parse(&input)?;
        if !revision || !bounded(&path) {
            return Err(invalid("guest revision path"));
        }
        return guest_revision(system, &at, &path, permissions, metadata);
    }
    let Input { path } = parse(&input)?;
    if !bounded(&path) {
        return Err(invalid("path"));
    }
    let path = Path::new(&path);
    let parent = path.parent().ok_or_else(|| invalid("path"))?;
    let name = path.file_name().ok_or_else(|| invalid("path"))?;
    let failed = || Failure::new("file.stat_failed", "cannot stat the named regular file");
    let parent = system
        .root()
        .join(parent.strip_prefix("/").map_err(|_| invalid("path"))?);
    // Through rustix: std drops `O_PATH` from `custom_flags` on musl, the executor's target.
    let parent = rustix::fs::open(
        &parent,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map(File::from)
    .map_err(|_| failed())?;
    let file = match openat(
        &parent,
        name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(file) => File::from(file),
        Err(rustix::io::Errno::NOENT) => return Ok(FileStat::Absent),
        Err(_) => return Err(failed()),
    };
    let metadata = file.metadata().map_err(|_| failed())?;
    if !metadata.is_file() {
        return Err(failed());
    }
    Ok(FileStat::Present {
        mtime_unix_seconds: metadata.mtime(),
    })
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "The flags represent independent properties of the request"
)]
fn guest_revision(
    system: &impl System,
    at: &crate::at::At,
    path: &str,
    permissions: bool,
    metadata: bool,
) -> Result<FileStat, Failure> {
    use std::time::Duration;

    let failed = || Failure::new("file.stat_failed", "cannot stat the named guest entry");
    let query = |argv: &[String]| crate::at::At::query_local(system, Duration::from_secs(10), argv);
    let guest = at.guest_with(system, query).map_err(|_| failed())?;
    let (parent, name) = crate::guest::split(path).ok_or_else(failed)?;
    let parent = guest
        .entry_across_mounts(parent)
        .map_err(|_| failed())?
        .ok_or_else(failed)?;
    if FileType::from_raw_mode(fstat(&parent).map_err(|_| failed())?.st_mode) != FileType::Directory
    {
        return Err(failed());
    }
    let observed = match openat(
        &parent,
        name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(entry) => {
            let stat = fstat(&entry).map_err(|_| failed())?;
            let kind = FileType::from_raw_mode(stat.st_mode);
            let permissions = if permissions {
                if !matches!(kind, FileType::Directory | FileType::RegularFile) {
                    return Err(failed());
                }
                let (uid, gid) = guest
                    .guest_ids(stat.st_uid, stat.st_gid)
                    .map_err(|_| failed())?;
                let acl = |name| match system.xattr(entry.as_fd(), name) {
                    Ok(read) => Ok(read.is_some()),
                    Err(error) if error.kind() == std::io::ErrorKind::Unsupported => Ok(false),
                    Err(_) => Err(failed()),
                };
                let access_acl = acl(crate::acl::ACCESS)?;
                let default_acl = kind == FileType::Directory && acl(crate::acl::DEFAULT)?;
                let after = fstat(&entry).map_err(|_| failed())?;
                if (after.st_ctime, after.st_ctime_nsec) != (stat.st_ctime, stat.st_ctime_nsec) {
                    return Err(failed());
                }
                Some(GuestPermissions {
                    uid,
                    gid,
                    mode: format!("{:04o}", stat.st_mode & 0o7777),
                    access_acl,
                    default_acl,
                })
            } else {
                None
            };
            let metadata = if metadata {
                let (uid, gid) = guest.guest_ids(stat.st_uid, stat.st_gid).map_err(|_| failed())?;
                Some(GuestMetadata {
                    revision: GuestRevision::from_stat(&stat).ok_or_else(failed)?,
                    uid,
                    gid,
                    mode: format!("{:04o}", stat.st_mode & 0o7777),
                    links: stat.st_nlink,
                })
            } else {
                None
            };
            FileStat::Revision {
                kind: crate::guest::kind_name(kind),
                ctime_unix_seconds: stat.st_ctime,
                ctime_nanoseconds: u32::try_from(stat.st_ctime_nsec).map_err(|_| failed())?,
                size: u64::try_from(stat.st_size).map_err(|_| failed())?,
                permissions,
                metadata,
            }
        }
        Err(rustix::io::Errno::NOENT) => FileStat::Absent,
        Err(_) => return Err(failed()),
    };
    at.still_with(&guest, query).map_err(|_| failed())?;
    Ok(observed)
}
