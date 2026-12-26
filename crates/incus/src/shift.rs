//! The id-map shift of one copy's root: each file's owner, group, file capability and POSIX ACLs go back from a map's host
//! ids to its namespace ids, within the root and once per inode.
//!
//! The root opens with no symbolic link on any part of its path. Below it, every entry opens relative to its folder's
//! descriptor with `openat2` and `RESOLVE_NO_XDEV | RESOLVE_NO_SYMLINKS | RESOLVE_BENEATH`, and every change acts on that
//! descriptor, so the walk never leaves the root: an entry that is a mount point, a bind mount of the same file system
//! included, fails the walk before that entry changes. A kernel without `openat2` fails it as [`io::ErrorKind::Unsupported`].

use std::collections::HashSet;
use std::io;
use std::os::fd::{AsFd, AsRawFd as _, OwnedFd};

use rustix::fs::{
    AtFlags, Dir, FileType, Gid, Mode, OFlags, ResolveFlags, Stat, Uid, XattrFlags, CWD,
};

/// One range of an Incus ID map, as Incus records it in `volatile.last_state.idmap`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct Range {
    pub(crate) isuid: bool,
    pub(crate) isgid: bool,
    pub(crate) hostid: u32,
    pub(crate) nsid: u32,
    pub(crate) maprange: u32,
}

impl Range {
    /// The namespace id of a host id in this range, or None when the id is outside it.
    fn back(&self, id: u32) -> Option<u32> {
        (self.hostid <= id && id - self.hostid < self.maprange)
            .then(|| id - self.hostid + self.nsid)
    }
}

const CAPABILITY: &str = "security.capability";
const ACCESS_ACL: &str = "system.posix_acl_access";
const DEFAULT_ACL: &str = "system.posix_acl_default";
/// A version 3 file capability: 20 bytes and the root id it applies to.
const CAPABILITY_V3: u32 = 0x0300_0000;
const ACL_USER: u16 = 0x02;
const ACL_GROUP: u16 = 0x08;

/// Opens `path` as a folder, refusing a symbolic link on any of its parts.
///
/// # Errors
///
/// A path with a link on it, or one that is not a folder this process can read; [`io::ErrorKind::Unsupported`] without
/// `openat2`.
pub(crate) fn open_root(path: &str) -> io::Result<OwnedFd> {
    opened(rustix::fs::openat2(
        CWD,
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
    ))
}

/// Opens one entry of `parent`, or `parent` itself as `.`, never through a link or onto another mount.
fn child(parent: impl AsFd, name: &std::ffi::CStr, flags: OFlags) -> io::Result<OwnedFd> {
    opened(rustix::fs::openat2(
        parent,
        name,
        flags | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_XDEV | ResolveFlags::NO_SYMLINKS | ResolveFlags::BENEATH,
    ))
}

/// An `openat2` answer as the walk reports it: no `openat2` is [`io::ErrorKind::Unsupported`], and a mount crossing says so.
fn opened(answer: rustix::io::Result<OwnedFd>) -> io::Result<OwnedFd> {
    answer.map_err(|errno| match errno {
        rustix::io::Errno::NOSYS => {
            io::Error::new(io::ErrorKind::Unsupported, "openat2 is unavailable")
        }
        rustix::io::Errno::XDEV => io::Error::other("a mount point inside the root"),
        errno => errno.into(),
    })
}

/// Shifts every file under `root`, and `root` itself, back by `ranges`: user ranges for owners, group ranges for groups.
/// An inode with several links is shifted once. Answers whether a file changed.
///
/// `expired` is asked before each entry, the root's first: once it answers true the walk stops with
/// [`io::ErrorKind::TimedOut`], also in the middle of a folder.
///
/// # Errors
///
/// A file the walk cannot read or change, or `expired`.
pub(crate) fn back(
    root: &OwnedFd,
    ranges: &[Range],
    expired: &mut dyn FnMut() -> bool,
) -> io::Result<bool> {
    let uids: Vec<&Range> = ranges.iter().filter(|range| range.isuid).collect();
    let gids: Vec<&Range> = ranges.iter().filter(|range| range.isgid).collect();
    let mut walk = Walk {
        uids: &uids,
        gids: &gids,
        seen: HashSet::new(),
    };
    let stop = || {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "the deadline passed during the walk",
        )
    };
    if expired() {
        return Err(stop());
    }
    let mut changed = walk.one(root, &rustix::fs::fstat(root)?)?;
    let mut folders = vec![Dir::read_from(root)?];
    while let Some(folder) = folders.last_mut() {
        if expired() {
            return Err(stop());
        }
        let Some(entry) = folder.next() else {
            folders.pop();
            continue;
        };
        let entry = entry?;
        let name = entry.file_name();
        if name == c"." || name == c".." {
            continue;
        }
        let file = child(folder.fd()?, name, OFlags::PATH)
            .map_err(|error| io::Error::new(error.kind(), format!("{name:?}: {error}")))?;
        let stat = rustix::fs::fstat(&file)?;
        changed |= walk.one(&file, &stat)?;
        if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
            let inner = child(&file, c".", OFlags::RDONLY | OFlags::DIRECTORY)?;
            folders.push(Dir::read_from(&inner)?);
        }
    }
    Ok(changed)
}

struct Walk<'a> {
    uids: &'a [&'a Range],
    gids: &'a [&'a Range],
    /// The inodes with more than one link already shifted.
    seen: HashSet<(u64, u64)>,
}

fn shifted(id: u32, maps: &[&Range]) -> u32 {
    maps.iter().find_map(|map| map.back(id)).unwrap_or(id)
}

/// The file behind a descriptor by its `/proc` path: what it names is the descriptor's own inode.
fn proc_path(fd: &impl AsFd) -> String {
    format!("/proc/self/fd/{}", fd.as_fd().as_raw_fd())
}

impl Walk<'_> {
    fn one(&mut self, file: &OwnedFd, held: &Stat) -> io::Result<bool> {
        let kind = FileType::from_raw_mode(held.st_mode);
        if held.st_nlink > 1
            && kind != FileType::Directory
            && !self.seen.insert((held.st_dev, held.st_ino))
        {
            return Ok(false);
        }
        let link = kind == FileType::Symlink;
        let (uid, gid) = (
            shifted(held.st_uid, self.uids),
            shifted(held.st_gid, self.gids),
        );
        let owner = (uid, gid) != (held.st_uid, held.st_gid);
        let path = proc_path(file);
        let mut attributes = Vec::new();
        // Most files have no xattrs. Only a successful empty list proves we can skip
        // all three reads. On an error use the original per-attribute checks.
        if !link
            && !matches!(
                rustix::fs::listxattr(path.as_str(), &mut [0_u8; 1][..]),
                Ok(0)
            )
        {
            for name in [CAPABILITY, ACCESS_ACL, DEFAULT_ACL] {
                if let Some(value) = get(&path, name)? {
                    attributes.push((name, value));
                }
            }
        }
        let mut changed = false;
        if owner {
            rustix::fs::chownat(
                file,
                "",
                Some(Uid::from_raw(uid)),
                Some(Gid::from_raw(gid)),
                AtFlags::EMPTY_PATH,
            )?;
            if !link && held.st_mode & 0o6000 != 0 {
                // chown can clear set-ID bits. Ordinary permission bits survive it.
                rustix::fs::chmod(path.as_str(), Mode::from_raw_mode(held.st_mode & 0o7777))?;
            }
            changed = true;
        }
        for (name, value) in attributes {
            let rewritten = if name == CAPABILITY {
                capability(&value, self.uids)
            } else {
                acl(&value, self.uids, self.gids)
            };
            if owner || rewritten != value {
                rustix::fs::setxattr(path.as_str(), name, &rewritten, XattrFlags::empty())?;
                changed = true;
            }
        }
        Ok(changed)
    }
}

/// A version 3 capability's root id shifted back; any other capability as it is.
fn capability(value: &[u8], uids: &[&Range]) -> Vec<u8> {
    let word = |at: usize| {
        value
            .get(at..at + 4)
            .and_then(|bytes| bytes.try_into().ok())
            .map(u32::from_le_bytes)
    };
    match (value.len(), word(0), word(20)) {
        (24, Some(magic), Some(root)) if magic & 0xff00_0000 == CAPABILITY_V3 => {
            let mut out = value.to_vec();
            out[20..24].copy_from_slice(&shifted(root, uids).to_le_bytes());
            out
        }
        _ => value.to_vec(),
    }
}

/// A POSIX ACL with its named user and group entries shifted back. The header is 4 bytes; each entry is a tag, a permission
/// and an id.
fn acl(value: &[u8], uids: &[&Range], gids: &[&Range]) -> Vec<u8> {
    let mut out = value.to_vec();
    let mut at = 4;
    while at + 8 <= value.len() {
        let tag = u16::from_le_bytes([value[at], value[at + 1]]);
        let id = u32::from_le_bytes([value[at + 4], value[at + 5], value[at + 6], value[at + 7]]);
        let mapped = match tag {
            ACL_USER => Some(shifted(id, uids)),
            ACL_GROUP => Some(shifted(id, gids)),
            _ => None,
        };
        if let Some(mapped) = mapped {
            out[at + 4..at + 8].copy_from_slice(&mapped.to_le_bytes());
        }
        at += 8;
    }
    out
}

/// An extended attribute of the file, or None when it has none or its file system keeps none.
pub(crate) fn get(path: &str, name: &str) -> io::Result<Option<Vec<u8>>> {
    let mut buffer = vec![0_u8; 256];
    loop {
        match rustix::fs::getxattr(path, name, &mut buffer[..]) {
            Ok(length) => {
                buffer.truncate(length);
                return Ok(Some(buffer));
            }
            Err(rustix::io::Errno::NODATA | rustix::io::Errno::OPNOTSUPP) => return Ok(None),
            Err(rustix::io::Errno::RANGE) if buffer.len() < 65_536 => {
                buffer.resize(buffer.len() * 4, 0);
            }
            Err(error) => return Err(error.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(hostid: u32, nsid: u32, maprange: u32) -> Range {
        Range {
            isuid: true,
            isgid: true,
            hostid,
            nsid,
            maprange,
        }
    }

    #[test]
    fn no_openat2_is_unsupported_and_a_mount_crossing_names_itself() {
        let kind = |errno| {
            opened(Err(errno))
                .map_err(|error| (error.kind(), error.to_string()))
                .expect_err("an error")
        };
        assert_eq!(kind(rustix::io::Errno::NOSYS).0, io::ErrorKind::Unsupported);
        assert_eq!(
            kind(rustix::io::Errno::XDEV).1,
            "a mount point inside the root"
        );
        assert_ne!(
            kind(rustix::io::Errno::ACCESS).0,
            io::ErrorKind::Unsupported
        );
    }

    #[test]
    fn ids_inside_a_range_go_back_and_others_stay() {
        let map = map(131_072, 0, 65_536);
        assert_eq!(shifted(131_072 + 2750, &[&map]), 2750);
        assert_eq!(shifted(42, &[&map]), 42);
    }

    #[test]
    fn a_v3_capability_gets_its_root_id_back_and_an_acl_its_named_ids() {
        let map = map(131_072, 0, 65_536);
        let mut cap = 0x0300_0000_u32.to_le_bytes().to_vec();
        cap.extend([0; 16]);
        cap.extend(131_072_u32.to_le_bytes());
        assert_eq!(&capability(&cap, &[&map])[20..], &0_u32.to_le_bytes());
        let mut v2 = 0x0200_0000_u32.to_le_bytes().to_vec();
        v2.extend([0; 16]);
        assert_eq!(
            capability(&v2, &[&map]),
            v2,
            "a version 2 capability has no root id"
        );
        let mut entries = vec![2, 0, 0, 0];
        for (tag, id) in [
            (0x01_u16, 0_u32),
            (ACL_USER, 131_072 + 2750),
            (ACL_GROUP, 131_072 + 2760),
        ] {
            entries.extend(tag.to_le_bytes());
            entries.extend(7_u16.to_le_bytes());
            entries.extend(id.to_le_bytes());
        }
        let shifted = acl(&entries, &[&map], &[&map]);
        assert_eq!(&shifted[16..20], &2750_u32.to_le_bytes());
        assert_eq!(&shifted[24..28], &2760_u32.to_le_bytes());
    }
}
