use std::fs::File;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;

use rustix::fs::{openat, Mode, OFlags};
use serde::{Deserialize, Serialize};

use crate::{bounded, invalid, parse, Failure, System};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    path: String,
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
}

/// Read metadata only. Absence requires a successful lookup in an opened parent directory.
///
/// # Errors
///
/// Refuses invalid paths, unavailable parents, special files and final symlinks.
pub fn file_stat(system: &impl System, input: &serde_json::Value) -> Result<FileStat, Failure> {
    let Input { path } = parse(input)?;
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
