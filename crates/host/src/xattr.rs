//! Extended attributes of an open descriptor, such as a file's access list, read and written by the descriptor itself so
//! the file that was checked is the one that changes. `dotenv.ensure` keeps a staged file's attributes with them.

use std::os::fd::BorrowedFd;

use rustix::fs::OFlags;

/// The path that names an `O_PATH` descriptor's own file, or `None` for a descriptor the `f*` calls take.
fn proc_path(fd: BorrowedFd<'_>) -> std::io::Result<Option<String>> {
    use std::os::fd::AsRawFd as _;
    Ok(rustix::fs::fcntl_getfl(fd)?
        .contains(OFlags::PATH)
        .then(|| format!("/proc/self/fd/{}", fd.as_raw_fd())))
}

/// The largest attribute value Linux holds (`XATTR_SIZE_MAX`).
const MOST: usize = 64 * 1024;

/// A descriptor's attribute, `None` when it has none, in a buffer of exactly its size. The read starts with a small buffer
/// and doubles it while the value does not fit, so it never relies on how a zero-length read reports the size.
pub(crate) fn read_xattr(fd: BorrowedFd<'_>, name: &str) -> std::io::Result<Option<Vec<u8>>> {
    let path = proc_path(fd)?;
    let get = |buffer: &mut [u8]| match &path {
        Some(path) => rustix::fs::getxattr(path.as_str(), name, buffer),
        None => rustix::fs::fgetxattr(fd, name, buffer),
    };
    let mut size = 256;
    loop {
        let mut buffer = vec![0_u8; size];
        match get(&mut buffer[..]) {
            Ok(length) => {
                buffer.truncate(length);
                return Ok(Some(buffer));
            }
            Err(rustix::io::Errno::RANGE) if size < MOST => size = (size * 2).min(MOST),
            Err(rustix::io::Errno::NODATA) => return Ok(None),
            Err(error) => return Err(error.into()),
        }
    }
}

/// Sets a descriptor's attribute to `value`, or removes it for `None`.
pub(crate) fn write_xattr(
    fd: BorrowedFd<'_>,
    name: &str,
    value: Option<&[u8]>,
) -> std::io::Result<()> {
    let path = proc_path(fd)?;
    let done = match (value, &path) {
        (Some(bytes), Some(path)) => {
            rustix::fs::setxattr(path.as_str(), name, bytes, rustix::fs::XattrFlags::empty())
        }
        (Some(bytes), None) => {
            rustix::fs::fsetxattr(fd, name, bytes, rustix::fs::XattrFlags::empty())
        }
        (None, Some(path)) => rustix::fs::removexattr(path.as_str(), name),
        (None, None) => rustix::fs::fremovexattr(fd, name),
    };
    match done {
        Ok(()) => Ok(()),
        // Removing an attribute that is not there leaves the path as asked.
        Err(rustix::io::Errno::NODATA) if value.is_none() => Ok(()),
        Err(error) => Err(error.into()),
    }
}
