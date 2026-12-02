use std::fs::File;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;

use rustix::fs::{fstat, openat, FileType, Mode, OFlags};
use serde::{Deserialize, Serialize};

use crate::{bounded, invalid, parse, Failure, System};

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
}

/// The modification time of one regular file, in UTC Unix seconds.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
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
    },
}

/// Read metadata only. Absence requires a successful lookup in an opened parent directory.
///
/// # Errors
///
/// Refuses invalid paths, unavailable parents, special files and final symlinks.
pub fn file_stat(system: &impl System, input: &serde_json::Value) -> Result<FileStat, Failure> {
    let (input, at) = crate::at::take(input)?;
    if let Some(at) = at {
        let RevisionInput { path, revision } = parse(&input)?;
        if !revision || !bounded(&path) {
            return Err(invalid("guest revision path"));
        }
        return guest_revision(system, &at, &path);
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
    let parent = File::options()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY)
        .open(parent)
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

fn guest_revision(
    system: &impl System,
    at: &crate::at::At,
    path: &str,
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
            FileStat::Revision {
                kind: crate::guest::kind_name(FileType::from_raw_mode(stat.st_mode)),
                ctime_unix_seconds: stat.st_ctime,
                ctime_nanoseconds: u32::try_from(stat.st_ctime_nsec).map_err(|_| failed())?,
                size: u64::try_from(stat.st_size).map_err(|_| failed())?,
            }
        }
        Err(rustix::io::Errno::NOENT) => FileStat::Absent,
        Err(_) => return Err(failed()),
    };
    at.still_with(&guest, query).map_err(|_| failed())?;
    Ok(observed)
}
