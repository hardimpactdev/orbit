//! `archive.pack` writes one archive file from one directory. It opens the source directory and the
//! archive parent, proves those handles are disjoint, and holds them for the listing, the scratch
//! file and publication. A directory that changes while the handles are acquired is not packed as
//! the opened tree. The pack refuses a file that changes while it is read, and a source that drifts
//! before publication. `archive.unpack` makes one directory from one local archive. The archive is
//! copied to a private snapshot and hashed as it is copied. The manifest and the extraction read
//! only that snapshot. The previous tree stays until the new tree has been read back and the held
//! parent is synced.
//!
//! `file.ensure` places archive bytes and, later, a link. Neither primitive downloads, copies to
//! another machine, or switches a current link.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read, Seek as _, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
#[cfg(test)]
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, RenameFlags, StatxFlags};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

#[cfg(test)]
use crate::fs::NOFOLLOW;
use crate::{absolute, invalid, parse, Failure, Ids, Owner, System, DIGEST};

/// Permission bits stored from an archive entry. Setuid, setgid and sticky are cleared on write.
const MODE_BITS: u32 = 0o777;
/// Mode bits compared on disk, including setuid, setgid and sticky.
const COMPARE_MODE: u32 = 0o7777;
/// Mode of a directory this primitive creates, including the destination root and any directory the
/// archive does not name.
const DIR_MODE: u32 = 0o755;
/// The stage directory is private until the rename.
const STAGE_MODE: u32 = 0o700;
/// How many entries one archive may hold.
const MAX_ENTRIES: usize = 1_000_000;
/// How many entry bytes one archive may expand to: 8 GiB.
const MAX_BYTES: u64 = 8 << 30;
/// Symlink hops followed inside one archive. The next hop is `ELOOP` on Linux.
const MAX_LINKS: usize = 40;
const CHUNK: usize = 8 * 1024;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    archive: String,
    sha256: String,
    destination: String,
    format: Format,
    #[serde(default)]
    owner: Option<ArchiveOwner>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
struct ArchiveOwner {
    uid: u32,
    gid: u32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NewInput {
    archive: String,
    sha256: String,
    destination: String,
    format: Format,
    owner: Owner,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GuestNewInput {
    at: crate::at::At,
    archive: String,
    sha256: String,
    destination: String,
    format: Format,
    owner: crate::at::Ids,
    #[serde(default)]
    replace_empty: bool,
}

/// The directory that an absent-only unpack published.
#[derive(Debug, Serialize)]
pub struct Unpacked {
    path: String,
    identity: crate::directory::DirectoryIdentity,
}

/// How the archive bytes are read. The order names one; the commands are fixed here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
enum Format {
    #[serde(rename = "tar")]
    Tar,
    #[serde(rename = "tar.gz")]
    TarGz,
}

/// One accepted entry, after its path has been checked.
#[derive(Debug, PartialEq, Eq)]
struct Raw {
    path: PathBuf,
    body: Body,
}

#[derive(Debug, PartialEq, Eq)]
enum Body {
    File {
        mode: u32,
        size: u64,
        sha256: String,
    },
    Dir {
        mode: u32,
    },
    Symlink {
        target: PathBuf,
    },
    Hardlink {
        target: PathBuf,
    },
}

/// What a path in the destination must hold for the archive to be there already.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Node {
    File {
        mode: u32,
        size: u64,
        sha256: String,
    },
    Dir {
        mode: u32,
    },
    Symlink {
        target: PathBuf,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    File,
    Dir,
    Symlink,
    Hard,
    Meta,
}

/// Where the staged tree goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    /// The destination is absent: one rename of the stage onto that name.
    Create,
    /// The destination is a different tree: one exchange, then the previous tree is removed.
    Exchange,
    /// The destination is an observed empty directory. Preserve it until verification commits.
    ExchangeEmpty((u64, u64)),
}

/// The archive file and the destination parent this call uses. Later steps read this file and
/// publish through this directory, not through a second lookup of either path.
struct Opened {
    archive: File,
    parent: OwnedFd,
    name: OsString,
}

/// The archive bytes this call will read. The file is private to this call and is unlinked before
/// the digest is checked, so later reads cannot observe a replacement of the caller's path.
struct Snapshot {
    file: File,
    parent: OwnedFd,
    name: OsString,
    linked: bool,
    digest: String,
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        if self.linked {
            let _ = rustix::fs::unlinkat(&self.parent, &self.name, AtFlags::empty());
        }
    }
}

impl Snapshot {
    /// Copies `archive` into a new file in `parent`, hashing the bytes that are written.
    fn capture(mut archive: File, parent: &OwnedFd, dest_name: &OsStr) -> Result<Self, Failure> {
        let parent = parent
            .try_clone()
            .map_err(|error| failed(error.to_string()))?;
        let (name, file) = create_file(&parent, dest_name, "snapshot")?;
        let mut snapshot = Self {
            file,
            parent,
            name,
            linked: true,
            digest: String::new(),
        };
        snapshot.digest = copy_hashed(&mut archive, &mut snapshot.file)
            .map_err(|error| failed(error.to_string()))?;
        snapshot
            .file
            .sync_all()
            .map_err(|error| failed(error.to_string()))?;
        snapshot
            .file
            .seek(io::SeekFrom::Start(0))
            .map_err(|error| failed(error.to_string()))?;
        rustix::fs::unlinkat(&snapshot.parent, &snapshot.name, AtFlags::empty())
            .map_err(|error| failed(error.to_string()))?;
        snapshot.linked = false;
        Ok(snapshot)
    }
}

/// A directory in the destination parent. Dropping it armed removes the stage, never the destination.
/// `archive.restore_failed` disarms it so the previous tree at that name is kept.
struct Stage {
    parent: OwnedFd,
    name: OsString,
    dir: OwnedFd,
    armed: bool,
}

impl Stage {
    fn create(parent: &OwnedFd, dest_name: &OsStr) -> Result<Self, Failure> {
        for _ in 0..64 {
            let name = scratch_name(dest_name, "archive");
            match rustix::fs::mkdirat(parent, &name, Mode::from_raw_mode(STAGE_MODE)) {
                Ok(()) => {
                    let dir = match open_dir(parent, &name) {
                        Ok(dir) => dir,
                        Err(error) => {
                            let _ = rustix::fs::unlinkat(parent, &name, AtFlags::REMOVEDIR);
                            return Err(failed(error.to_string()));
                        }
                    };
                    if let Err(error) = rustix::fs::fchmod(&dir, Mode::from_raw_mode(STAGE_MODE)) {
                        let _ = rustix::fs::unlinkat(parent, &name, AtFlags::REMOVEDIR);
                        return Err(failed(error.to_string()));
                    }
                    let parent = parent
                        .try_clone()
                        .map_err(|error| failed(error.to_string()))?;
                    return Ok(Self {
                        parent,
                        name,
                        dir,
                        armed: true,
                    });
                }
                Err(Errno::EXIST) => {}
                Err(error) => return Err(failed(error.to_string())),
            }
        }
        Err(failed("no free scratch name"))
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        if self.armed {
            let _ = remove_tree(&self.parent, &self.name);
        }
    }
}

/// Unpacks one local archive into `destination` and answers how many changes it made: `1` when the
/// staged tree is renamed into place, `0` when the directory already holds that tree.
///
/// The archive file and the destination parent are opened once. Disjointness is proved on those
/// descriptors, including a mount on the archive file. Ancestors above each opened directory are
/// read from that directory. The stage, the rename and the parent sync use the opened parent. An
/// entry that escapes the destination, an absolute path, and a symlink chain that resolves outside
/// are refused, and the previous tree stays.
///
/// # Errors
///
/// `host.input_invalid` for an input outside the admitted shape, `archive.digest_mismatch` when the
/// snapshot's hash differs, `archive.entry_refused` for an entry that is not a safe file, directory
/// or link inside the destination, `archive.unpack_failed` for a failed read, write or read-back
/// before the commit point, `archive.restore_failed` when the previous tree cannot be restored (its
/// copy stays beside the destination when the exchange back fails), and `archive.cleanup_failed`
/// when removing the previous tree fails after the commit.
pub fn archive_unpack(system: &impl System, input: &serde_json::Value) -> Result<u32, Failure> {
    if input.get("owner").is_some_and(serde_json::Value::is_null)
        || input.as_array().is_some_and(|fields| fields.len() > 4)
    {
        return Err(invalid("archive owner"));
    }
    let input: Input = parse(input)?;
    let (parent, name, mut snapshot, want) = read_archive(system, &input)?;
    let owner = input.owner.map(|owner| Ids { uid: owner.uid, gid: owner.gid, mode: DIR_MODE });
    match disposition(&parent, &name, &want, owner.unwrap_or_else(default_ids))? {
        None => Ok(0),
        Some(Place::Exchange) if owner.is_some() => Err(failed("the owned stage already has a different tree")),
        Some(place) => install(
            &parent,
            &name,
            place,
            &mut snapshot.file,
            input.format,
            &want,
            (owner, || Ok(())),
        )
        .map(|_| 1),
    }
}

/// Publish a digest-checked archive into a vacant directory with the specified owner and mode.
/// Returns the precise installed directory identity for later compensation.
///
/// # Errors
/// Refuses an occupied destination, unsafe archive entries, or a failed verification.
pub fn archive_unpack_new(
    system: &impl System,
    raw: &serde_json::Value,
) -> Result<Unpacked, Failure> {
    if raw.get("at").is_some() {
        return archive_unpack_guest(system, raw);
    }
    let raw: NewInput = parse(raw)?;
    if !raw.owner.valid() {
        return Err(invalid("archive owner"));
    }
    let owner = raw.owner.ids(system, "archive.unpack_failed")?;
    let input = Input {
        archive: raw.archive,
        sha256: raw.sha256,
        destination: raw.destination,
        format: raw.format,
        owner: None,
    };
    let (parent, name, mut snapshot, want) = read_archive(system, &input)?;
    publish_new(&input, &parent, &name, &mut snapshot, &want, (owner, || Ok(())), false)
}

fn archive_unpack_guest(
    system: &impl System,
    raw: &serde_json::Value,
) -> Result<Unpacked, Failure> {
    if !crate::at::objects(raw, &[&["at"], &["at", "instance"], &["owner"]]) {
        return Err(invalid("at and owner are objects"));
    }
    let order: GuestNewInput = parse(raw)?;
    let input = Input {
        archive: order.archive,
        sha256: order.sha256,
        destination: order.destination,
        format: order.format,
        owner: None,
    };
    let Some(mode) = order.owner.bits() else {
        return Err(invalid("guest archive owner"));
    };
    if !order.at.valid()
        || !crate::bounded(&input.archive)
        || !crate::bounded(&input.destination)
        || !DIGEST.is_match(&input.sha256)
        || [0, u32::MAX].contains(&order.owner.uid)
        || [0, u32::MAX].contains(&order.owner.gid)
    {
        return Err(invalid("guest archive input"));
    }
    let guest = order.at.guest(system).map_err(failed)?;
    let (parent_path, name) = crate::guest::split(&input.destination)
        .ok_or_else(|| invalid("guest archive destination"))?;
    let parent = guest
        .folder(parent_path)
        .map_err(failed)?
        .ok_or_else(|| failed("the guest destination parent is missing"))?;
    let owner = guest
        .host_ids(Ids {
            uid: order.owner.uid,
            gid: order.owner.gid,
            mode,
        })
        .map_err(failed)?;
    let (source, source_name, _) = open_parent(&system.path(&input.archive))?;
    let archive = open_archive_at(&source, &source_name)?;
    let mut snapshot = Snapshot::capture(archive, &source, &source_name)?;
    let want = checked_manifest(&mut snapshot, &input)?;
    let unchanged = || {
        order.at.still(system, &guest).map_err(failed)?;
        let current = guest
            .folder(parent_path)
            .map_err(failed)?
            .ok_or_else(|| failed("the guest destination parent disappeared"))?;
        if held_inode(&parent)? != held_inode(&current)? {
            return Err(failed("the guest destination parent changed"));
        }
        Ok(())
    };
    unchanged()?;
    publish_new(
        &input,
        &parent,
        OsStr::new(name),
        &mut snapshot,
        &want,
        (owner, unchanged),
        order.replace_empty,
    )
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "The flags represent independent properties of the request"
)]
fn publish_new(
    input: &Input,
    parent: &OwnedFd,
    name: &OsStr,
    snapshot: &mut Snapshot,
    want: &BTreeMap<PathBuf, Node>,
    publication: (Ids, impl Fn() -> Result<(), Failure>),
    replace_empty: bool,
) -> Result<Unpacked, Failure> {
    let place = match rustix::fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Err(Errno::NOENT) => Place::Create,
        Ok(stat) if replace_empty && FileType::from_raw_mode(stat.st_mode).is_dir() => {
            Place::ExchangeEmpty(empty_identity(parent, name)?)
        }
        Ok(_) => {
            return Err(Failure::new(
                "archive.destination_occupied",
                "the destination already exists",
            ))
        }
        Err(error) => return Err(failed(error.to_string())),
    };
    let (owner, unchanged) = publication;
    let (device, inode) = install(
        parent,
        name,
        place,
        &mut snapshot.file,
        input.format,
        want,
        (Some(owner), unchanged),
    )?;
    Ok(Unpacked {
        path: input.destination.clone(),
        identity: crate::directory::DirectoryIdentity { device, inode },
    })
}

fn empty_identity(parent: &OwnedFd, name: &OsStr) -> Result<(u64, u64), Failure> {
    let dir = open_dir(parent, name).map_err(|error| failed(error.to_string()))?;
    if !list_names(&dir).map_err(|error| failed(error.to_string()))?.is_empty() {
        return Err(Failure::new("archive.destination_occupied", "the destination is not empty"));
    }
    held_inode(&dir)
}

type ReadArchive = (OwnedFd, OsString, Snapshot, BTreeMap<PathBuf, Node>);

fn read_archive(system: &impl System, input: &Input) -> Result<ReadArchive, Failure> {
    if !absolute(&input.archive) || !absolute(&input.destination) || !DIGEST.is_match(&input.sha256)
    {
        return Err(invalid("archive"));
    }
    if input.owner.is_some_and(|owner| owner.uid == 0 || owner.gid == 0 || owner.uid == u32::MAX || owner.gid == u32::MAX) {
        return Err(invalid("archive owner"));
    }
    let archive = system.path(&input.archive);
    let destination = system.path(&input.destination);
    let opened = if input.owner.is_some() {
        owned_stage(&archive, &destination)?
    } else {
        distinct(&archive, &destination)?
    };
    let mut snapshot = Snapshot::capture(opened.archive, &opened.parent, &opened.name)?;
    let want = checked_manifest(&mut snapshot, input)?;
    Ok((opened.parent, opened.name, snapshot, want))
}

fn checked_manifest(
    snapshot: &mut Snapshot,
    input: &Input,
) -> Result<BTreeMap<PathBuf, Node>, Failure> {
    if snapshot.digest != input.sha256 {
        return Err(Failure::new(
            "archive.digest_mismatch",
            format!(
                "the archive hashes to {}, not {}",
                snapshot.digest, input.sha256
            ),
        ));
    }
    #[cfg(test)]
    note_snapshot()?;
    manifest(&mut snapshot.file, input.format)
}

/// An owned stage derives both distinct names from one canonical parent descriptor. Neither child can be a mount.
fn owned_stage(archive: &Path, destination: &Path) -> Result<Opened, Failure> {
    let parent = archive.parent().filter(|parent| Some(*parent) == destination.parent())
        .ok_or_else(|| invalid("an owned archive and its destination must be siblings"))?;
    let archive_name = archive.file_name().ok_or_else(|| invalid("archive name"))?;
    let name = destination.file_name().filter(|name| *name != archive_name)
        .ok_or_else(|| invalid("archive destination"))?.to_os_string();
    let parent = open_nofollow(parent)?;
    let stat = rustix::fs::fstat(&parent).map_err(|_| undetermined())?;
    if stat.st_uid != installed_owner().0 || stat.st_mode & 0o022 != 0 {
        return Err(failed("the destination parent must be owned by the executor and protected from other writers"));
    }
    let archive = open_archive_at(&parent, archive_name)?;
    let parent_mount = mount_id(&parent)?;
    if mount_id(&archive)? != parent_mount {
        return Err(undetermined());
    }
    match open_dir(&parent, &name) {
        Ok(existing) if mount_id(&existing)? == parent_mount => {}
        Err(Errno::NOENT) => {}
        _ => return Err(undetermined()),
    }
    Ok(Opened { archive, parent, name })
}

/// The opened archive and destination parent, or `host.input_invalid` when one location contains
/// the other or a mount hides whether the two are disjoint.
fn distinct(archive: &Path, dest: &Path) -> Result<Opened, Failure> {
    let (archive_dir, archive_name, archive_path) = open_parent(archive)?;
    let (dest_dir, dest_name, dest_path) = open_parent(dest)?;
    // A missing archive under the destination is still overlap. Opening the file comes after.
    if nests(&archive_path, &dest_path) {
        return Err(invalid("the archive and the destination overlap"));
    }
    let archive_file = open_archive_at(&archive_dir, &archive_name)?;
    let mounts = load_mounts()?;
    let file_mount = mounted_file(&archive_file, &archive_dir, &mounts)?;
    prove_disjoint(
        &archive_path,
        &dest_path,
        &mounts,
        &Proof {
            archive_dir: &archive_dir,
            dest_dir: &dest_dir,
            dest_name: &dest_name,
            file_mount,
        },
    )?;
    Ok(Opened {
        archive: archive_file,
        parent: dest_dir,
        name: dest_name,
    })
}

/// The parent directory, the final name, and the path with that parent resolved. The final
/// component is not followed.
fn open_parent(path: &Path) -> Result<(OwnedFd, OsString, PathBuf), Failure> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| failed("the path has no parent"))?;
    let name = path
        .file_name()
        .ok_or_else(|| failed("the path has no name"))?
        .to_os_string();
    let resolved = match fs::canonicalize(parent) {
        Ok(resolved) => resolved,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(failed("a parent directory is missing"))
        }
        Err(error) => return Err(failed(error.to_string())),
    };
    let fd = rustix::fs::open(
        &resolved,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| failed(error.to_string()))?;
    let anchored = resolved.join(&name);
    Ok((fd, name, anchored))
}

fn nests(archive: &Path, dest: &Path) -> bool {
    archive.starts_with(dest) || dest.starts_with(archive)
}

/// The directories this call holds, and the mount on the archive file.
struct Proof<'a> {
    archive_dir: &'a OwnedFd,
    dest_dir: &'a OwnedFd,
    dest_name: &'a OsStr,
    file_mount: Option<&'a Mount>,
}

/// Refuses when the paths nest, when one opened directory's tree contains the other, or when a
/// mount on that walk has no visible source. Ancestors above an opened directory are opened from
/// that directory. `file_mount` is the mount on the opened archive file. A bind of a descendant is
/// followed back to that source, so the destination root is not hidden by the path the caller spelled.
fn prove_disjoint(
    archive: &Path,
    dest: &Path,
    mounts: &[Mount],
    proof: &Proof<'_>,
) -> Result<(), Failure> {
    if nests(archive, dest) || same_tree(archive, mounts, proof)? {
        return Err(invalid("the archive and the destination overlap"));
    }
    Ok(())
}

fn same_tree(archive: &Path, mounts: &[Mount], proof: &Proof<'_>) -> Result<bool, Failure> {
    #[cfg(test)]
    shift_ancestor()?;
    let dest_id = directory_at(proof.dest_dir, proof.dest_name)?;
    if bound_overlaps(archive, mounts, proof.file_mount, dest_id)? {
        return Ok(true);
    }
    if held_overlaps(proof.archive_dir, mounts, dest_id)? {
        return Ok(true);
    }
    // The archive is a file in the operation. This direction covers a directory at that path.
    // Its ancestors are the opened destination parent and that directory's parents.
    held_overlaps(proof.dest_dir, mounts, directory_id(archive)?)
}

fn directory_id(path: &Path) -> Result<Option<(u64, u64)>, Failure> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(Some((meta.dev(), meta.ino()))),
        Ok(_) => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(failed(error.to_string())),
    }
}

fn directory_at(dir: &OwnedFd, name: &OsStr) -> Result<Option<(u64, u64)>, Failure> {
    match rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::Directory => {
            Ok(Some((stat.st_dev, stat.st_ino)))
        }
        Ok(_) | Err(Errno::NOENT) => Ok(None),
        Err(error) => Err(failed(error.to_string())),
    }
}

/// How far a chain of bind mounts is followed. The next one cannot be proved disjoint.
const MAX_BIND: usize = 40;
/// How many parents one directory walk may open. The next one cannot be proved disjoint.
const MAX_ANCESTOR: usize = 4096;

/// One row of `/proc/self/mountinfo`: the mount id, the device, the path inside that filesystem,
/// and the mount point.
#[derive(Debug)]
struct Mount {
    id: u64,
    device: String,
    root: PathBuf,
    point: PathBuf,
}

fn undetermined() -> Failure {
    invalid("the archive and the destination cannot be proved disjoint")
}

fn load_mounts() -> Result<Vec<Mount>, Failure> {
    let text = fs::read_to_string("/proc/self/mountinfo").map_err(|_| undetermined())?;
    let mounts: Vec<Mount> = text.lines().filter_map(parse_mount_line).collect();
    if mounts.is_empty() {
        return Err(undetermined());
    }
    Ok(mounts)
}

fn parse_mount_line(line: &str) -> Option<Mount> {
    let mut fields = line.split_whitespace();
    let id = fields.next()?.parse().ok()?;
    let _parent = fields.next()?;
    let device = fields.next()?.to_owned();
    let root = unescape(fields.next()?);
    let point = canonical_mount(unescape(fields.next()?));
    if !fields.any(|field| field == "-") {
        return None;
    }
    Some(Mount {
        id,
        device,
        root,
        point,
    })
}

fn canonical_mount(path: PathBuf) -> PathBuf {
    fs::canonicalize(&path).unwrap_or(path)
}

/// Mountinfo writes a space, tab, newline or backslash in a path as an octal escape.
fn unescape(field: &str) -> PathBuf {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if let Some(value) = escaped_byte(bytes, index) {
            out.push(value);
            index += 4;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    PathBuf::from(OsStr::from_bytes(&out))
}

fn escaped_byte(bytes: &[u8], index: usize) -> Option<u8> {
    if bytes.get(index) != Some(&b'\\') || index + 4 > bytes.len() {
        return None;
    }
    let digits = &bytes[index + 1..index + 4];
    if digits.iter().any(|digit| !(b'0'..=b'7').contains(digit)) {
        return None;
    }
    let value = digits
        .iter()
        .fold(0u16, |acc, digit| acc * 8 + u16::from(digit - b'0'));
    u8::try_from(value).ok()
}

/// The mount of the opened archive file when that file is a mount point, from the file descriptor
/// rather than a second lookup of its path.
fn mounted_file<'a>(
    file: &File,
    parent: &OwnedFd,
    mounts: &'a [Mount],
) -> Result<Option<&'a Mount>, Failure> {
    let file_id = mount_id(file)?;
    if file_id == mount_id(parent)? {
        return Ok(None);
    }
    mounts
        .iter()
        .find(|mount| mount.id == file_id)
        .map(Some)
        .ok_or_else(undetermined)
}

fn mount_id(fd: impl AsFd) -> Result<u64, Failure> {
    let held = rustix::fs::statx(fd, "", AtFlags::EMPTY_PATH, StatxFlags::MNT_ID)
        .map_err(|_| undetermined())?;
    if held.stx_mask & StatxFlags::MNT_ID.bits() == 0 {
        return Err(undetermined());
    }
    Ok(held.stx_mnt_id)
}

/// Whether a mount named on `archive` puts `target` in its source's parent chain. The opened file
/// wins when it carries the mount. Otherwise the mount table row for the archive path, and the row
/// for its parent directory, do. A source that is not visible cannot be proved disjoint.
fn bound_overlaps(
    archive: &Path,
    mounts: &[Mount],
    file_mount: Option<&Mount>,
    target: Option<(u64, u64)>,
) -> Result<bool, Failure> {
    let mut seen = BTreeSet::new();
    let mounted = match file_mount {
        Some(mount) => Some(mount),
        None => mount_at(archive, mounts),
    };
    if let Some(mount) = mounted {
        if mount_overlaps(mount, mounts, target, &mut seen, 1)? {
            return Ok(true);
        }
    }
    if let Some(parent) = archive.parent() {
        if let Some(mount) = mount_at(parent, mounts) {
            if mount_overlaps(mount, mounts, target, &mut seen, 1)? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn mount_overlaps(
    mount: &Mount,
    mounts: &[Mount],
    target: Option<(u64, u64)>,
    seen: &mut BTreeSet<(u64, u64, u64)>,
    depth: usize,
) -> Result<bool, Failure> {
    match bind_source(mount, mounts)? {
        Some(source) => source_overlaps(&source, mounts, target, seen, depth),
        None => Ok(false),
    }
}

/// Ancestors of `start`, including `start`, by opening `..` from that directory. `Ok(true)` when
/// `target` is one of them. `Ok(false)` when the walk reaches the root without it. A mount crossed
/// here is followed from the descriptor's mount id. A source that is not visible cannot be proved.
fn held_overlaps(
    start: &OwnedFd,
    mounts: &[Mount],
    target: Option<(u64, u64)>,
) -> Result<bool, Failure> {
    let mut seen = BTreeSet::new();
    walk_held(start, mounts, target, &mut seen, 0)
}

fn walk_held(
    start: &OwnedFd,
    mounts: &[Mount],
    target: Option<(u64, u64)>,
    seen: &mut BTreeSet<(u64, u64, u64)>,
    depth: usize,
) -> Result<bool, Failure> {
    if depth > MAX_BIND {
        return Err(undetermined());
    }
    let mut current = start.try_clone().map_err(|_| undetermined())?;
    let mut steps = 0usize;
    loop {
        steps += 1;
        if steps > MAX_ANCESTOR {
            return Err(undetermined());
        }
        let held = rustix::fs::fstat(&current).map_err(|_| undetermined())?;
        let ino = (held.st_dev, held.st_ino);
        let mnt = mount_id(&current)?;
        if !seen.insert((mnt, ino.0, ino.1)) {
            return Ok(false);
        }
        if target == Some(ino) {
            return Ok(true);
        }
        let parent = open_dir(&current, OsStr::new("..")).map_err(|_| undetermined())?;
        let parent_stat = rustix::fs::fstat(&parent).map_err(|_| undetermined())?;
        let parent_ino = (parent_stat.st_dev, parent_stat.st_ino);
        let parent_mnt = mount_id(&parent)?;
        let at_root = parent_ino == ino && parent_mnt == mnt;
        if parent_mnt != mnt || at_root {
            let mount = mounts
                .iter()
                .find(|mount| mount.id == mnt)
                .ok_or_else(undetermined)?;
            if mount_overlaps(mount, mounts, target, seen, depth + 1)? {
                return Ok(true);
            }
        }
        if at_root {
            return Ok(false);
        }
        current = parent;
    }
}

fn source_overlaps(
    source: &Path,
    mounts: &[Mount],
    target: Option<(u64, u64)>,
    seen: &mut BTreeSet<(u64, u64, u64)>,
    depth: usize,
) -> Result<bool, Failure> {
    let Some(parent) = source
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    else {
        return Ok(false);
    };
    let fd = open_nofollow(parent)?;
    walk_held(&fd, mounts, target, seen, depth)
}

/// `path` opened one component at a time, without following a link. A link, or any other failure
/// to land on that directory, means the source tree is not the one this call can prove.
fn open_nofollow(path: &Path) -> Result<OwnedFd, Failure> {
    if !path.is_absolute() {
        return Err(undetermined());
    }
    let mut fd = rustix::fs::open(
        "/",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| undetermined())?;
    for component in path.components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(name) => {
                fd = open_dir(&fd, name).map_err(|_| undetermined())?;
            }
            Component::ParentDir | Component::Prefix(_) => return Err(undetermined()),
        }
    }
    Ok(fd)
}

fn mount_at<'a>(dir: &Path, mounts: &'a [Mount]) -> Option<&'a Mount> {
    mounts.iter().rev().find(|mount| mount.point == dir)
}

/// The host path of a bind whose filesystem root is a subdirectory or a file, or `None` when the
/// mount is that filesystem's own root. No visible mount of the same device means the source is hidden.
fn bind_source(mount: &Mount, mounts: &[Mount]) -> Result<Option<PathBuf>, Failure> {
    if mount.root == Path::new("/") {
        return Ok(None);
    }
    let base = mounts
        .iter()
        .filter(|other| {
            other.device == mount.device
                && other.root != mount.root
                && mount.root.starts_with(&other.root)
        })
        .max_by_key(|other| other.root.as_os_str().len());
    let Some(base) = base else {
        // A container's namespace root can be a subdirectory of a filesystem whose
        // enclosing mount is invisible. Nothing here can address that hidden ancestor.
        if mount.point == Path::new("/") {
            return Ok(None);
        }
        return Err(undetermined());
    };
    let rest = mount
        .root
        .strip_prefix(&base.root)
        .map_err(|_| undetermined())?;
    Ok(Some(base.point.join(rest)))
}

/// True when `dir` is `needle`, or `needle` is an ancestor of `dir`. A bind of a descendant is
/// followed back to its source, so the opened directory is not hidden by the path that reached it.
fn holds_opened(dir: &OwnedFd, needle: (u64, u64), mounts: &[Mount]) -> Result<bool, Failure> {
    let mut pending = vec![dir.try_clone().map_err(|_| undetermined())?];
    let mut seen = BTreeSet::new();
    let mut binds = 0usize;
    while let Some(current) = pending.pop() {
        let id = proof_inode(&current)?;
        if !seen.insert(id) {
            continue;
        }
        if id == needle {
            return Ok(true);
        }
        let parent = parent_handle(&current)?;
        let parent_id = proof_inode(&parent)?;
        if parent_id == id {
            continue;
        }
        let current_mount = mount_id(&current)?;
        if mount_id(&parent)? != current_mount {
            let mount = mount_by_id(current_mount, mounts)?;
            if let Some(source) = bind_source(mount, mounts)? {
                binds += 1;
                if binds > MAX_BIND {
                    return Err(undetermined());
                }
                let source_dir = open_proof(&source)?;
                if proof_inode(&source_dir)? != id {
                    return Err(undetermined());
                }
                pending.push(parent_handle(&source_dir)?);
            }
        }
        pending.push(parent);
    }
    Ok(false)
}

fn proof_inode(fd: &OwnedFd) -> Result<(u64, u64), Failure> {
    let stat = rustix::fs::fstat(fd).map_err(|_| undetermined())?;
    Ok((stat.st_dev, stat.st_ino))
}

fn parent_handle(dir: &OwnedFd) -> Result<OwnedFd, Failure> {
    rustix::fs::openat(
        dir,
        "..",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| undetermined())
}

fn open_proof(path: &Path) -> Result<OwnedFd, Failure> {
    rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| undetermined())
}

fn mount_by_id(id: u64, mounts: &[Mount]) -> Result<&Mount, Failure> {
    mounts
        .iter()
        .find(|mount| mount.id == id)
        .ok_or_else(undetermined)
}

/// One archive file packed from `source`. `sha256` is the digest of that file, `entries` how many
/// files, directories and links it carries, and `changes` is 0 when that file already holds the bytes and the full mode.
///
/// The source directory and the archive parent are opened and held. Disjointness is proved on
/// those handles before the scratch file is created. Listing and publication use the handles, so
/// a changed ancestor does not redirect the pack. A directory that changes while the handles are
/// acquired is not packed as the opened tree. While a file is read, that opened inode is checked
/// again. Before publication, the source snapshot is checked again and drift discards the scratch.
///
/// # Errors
///
/// `host.input_invalid` when the input is outside the admitted shape, the locations overlap, or
/// disjointness cannot be established. `archive.entry_refused` when an entry is not a file,
/// directory or link, or the tree is past the size cap. `archive.pack_failed` when a read, a write
/// or the read-back fails, a directory changes while the handles are acquired, or the source
/// changes during the pack.
#[expect(
    clippy::too_many_lines,
    reason = "Keep validation, execution, and settlement of this primitive together"
)]
pub fn archive_pack(system: &impl System, input: &serde_json::Value) -> Result<Packed, Failure> {
    let input: PackInput = parse(input)?;
    let mode = mode_bits(&input.mode)?;
    if !absolute(&input.source) || !absolute(&input.archive) {
        return Err(invalid("archive"));
    }
    let checked = open_checked(&system.path(&input.source), &system.path(&input.archive))?;
    if let Some(identity) = input.source_identity {
        if input.checkout.is_some() {
            return Err(invalid("the source has two identity bindings"));
        }
        if held_inode(&checked.source)? != (identity.device, identity.inode) {
            return Err(pack_failed("the source identity changed"));
        }
    }
    #[cfg(test)]
    note_checked()?;
    let checkout = input
        .checkout
        .as_ref()
        .map(|checkout| open_checkout(system, &checked, &input.source, checkout))
        .transpose()?;
    let mut parts = Vec::new();
    match &checkout {
        None => parts.push(PackPart::new(&checked.source, "", Include::All)?),
        Some(checkout) => {
            parts.push(PackPart::new(
                &checked.source,
                "",
                Include::Checkout(&checkout.environment),
            )?);
            parts.push(PackPart::new(
                &checkout.common,
                ".git",
                Include::Common(&checkout.overlay),
            )?);
            if let Some(git) = &checkout.git {
                parts.push(PackPart::new(
                    git,
                    ".git",
                    Include::Exact(&checkout.overlay),
                )?);
            }
        }
    }
    let entries = parts
        .iter()
        .map(|part| part.entries.len() + usize::from(matches!(part.include, Include::Common(_))))
        .sum::<usize>();
    if entries > entry_limit() {
        return Err(refused("the archive has too many entries"));
    }
    let entries =
        u32::try_from(entries).map_err(|_| refused("the archive has too many entries"))?;
    if let Some(checkout) = &checkout {
        checkout.refuse_environment_alias(&parts)?;
    }
    parts
        .iter()
        .flat_map(|part| &part.entries)
        .filter(|item| matches!(item.kind, ListedKind::File))
        .try_fold(0u64, |mut bytes, item| {
            account(&mut bytes, item.len)?;
            Ok::<_, Failure>(bytes)
        })?;
    let mut scratch = PackScratch::create(&checked.archive, &checked.archive_name)?;
    fill(&mut scratch.file, input.format, &parts)?;
    scratch
        .file
        .sync_all()
        .map_err(|error| pack_failed(error.to_string()))?;
    let digest = hash_file(&mut scratch.file).map_err(|error| pack_failed(error.to_string()))?;
    #[cfg(test)]
    note_packed()?;
    for part in &parts {
        confirm_source(part.root, &part.entries, part.include)?;
    }
    if let Some(checkout) = &checkout {
        checkout.confirm()?;
        checkout.refuse_environment_alias(&parts)?;
    }
    let changes = place_archive(&checked, &scratch, &digest, mode)?;
    scratch.disarm();
    rustix::fs::fsync(&checked.archive).map_err(|error| pack_failed(error.to_string()))?;
    let mut written = open_published(&checked.archive, &checked.archive_name)?;
    let read_back = hash_file(&mut written).map_err(|error| pack_failed(error.to_string()))?;
    if read_back != digest {
        return Err(pack_failed("the archive read-back differs"));
    }
    let bound = input.checkout.is_some() || input.source_identity.is_some();
    let bytes = bound
        .then(|| {
            written
                .metadata()
                .map(|metadata| metadata.len())
                .map_err(|error| pack_failed(error.to_string()))
        })
        .transpose()?;
    Ok(Packed {
        sha256: digest,
        entries,
        changes,
        bytes,
        archive: bound.then_some(input.archive),
    })
}

/// What `archive.pack` answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Packed {
    /// The SHA-256 of the archive file.
    pub sha256: String,
    /// How many files, directories and links the archive carries.
    pub entries: u32,
    /// 0 when the file already held these bytes, else 1.
    pub changes: u32,
    /// Archive length needed by a bounded cross-Node checkout relay.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    /// Archive name used to bind checkout delivery to the file just written.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archive: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PackInput {
    source: String,
    archive: String,
    format: Format,
    mode: String,
    checkout: Option<CheckoutInput>,
    source_identity: Option<crate::directory::DirectoryIdentity>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckoutInput {
    git_dir: String,
    common_dir: String,
    environment: PathBuf,
    identity: crate::directory::DirectoryIdentity,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LayoutInput {
    source: String,
    common_dir: Option<String>,
}

/// Locations of an admitted checkout and its Git metadata.
#[derive(Debug, Serialize)]
pub struct CheckoutLayout {
    source: String,
    git_dir: String,
    common_dir: String,
    identity: crate::directory::DirectoryIdentity,
}

/// Observe the plain Git layout of an admitted checkout without running Git as root.
///
/// # Errors
/// Refuses symlink ancestors, changed Git metadata, or a worktree outside the admitted common directory.
pub fn archive_checkout_read(
    system: &impl System,
    raw: &serde_json::Value,
) -> Result<CheckoutLayout, Failure> {
    let order: LayoutInput = parse(raw)?;
    if !crate::bounded(&order.source)
        || order
            .common_dir
            .as_deref()
            .is_some_and(|path| !crate::bounded(path))
    {
        return Err(invalid("checkout archive paths"));
    }
    let source = &system.path(&order.source);
    let root = open_nofollow(source)?;
    let config = if let Some(common) = &order.common_dir {
        let common = system.path(common);
        let git = control_path(&root, ".git", "gitdir: ", source)?;
        if git.parent() != Some(common.join("worktrees").as_path()) {
            return Err(pack_failed(
                "the worktree is outside the admitted Git directory",
            ));
        }
        let held = open_nofollow(&git)?;
        if control_path(&held, "commondir", "", &git)? != common
            || control_path(&held, "gitdir", "", &git)? != source.join(".git")
        {
            return Err(pack_failed("the Git layout control changed"));
        }
        (git, common)
    } else {
        let git = source.join(".git");
        open_dir(&root, OsStr::new(".git"))
            .map_err(|_| pack_failed("missing ordinary Git directory"))?;
        (git.clone(), git)
    };
    let (device, inode) = held_inode(&root)?;
    let report_path = |directory: &Path| {
        directory
            .strip_prefix(system.root())
            .ok()
            .and_then(Path::to_str)
            .map(|path| format!("/{path}"))
            .filter(|path| crate::bounded(path))
            .ok_or_else(|| pack_failed("the Git directory has no reportable path"))
    };
    Ok(CheckoutLayout {
        source: order.source,
        git_dir: report_path(&config.0)?,
        common_dir: report_path(&config.1)?,
        identity: crate::directory::DirectoryIdentity { device, inode },
    })
}

const WORKTREE_OVERLAY: [&str; 4] = ["HEAD", "index", "ORIG_HEAD", "logs/HEAD"];

struct CheckedCheckout {
    worktree_path: PathBuf,
    worktree_identity: (u64, u64),
    git_path: PathBuf,
    common_path: PathBuf,
    git: Option<OwnedFd>,
    common: OwnedFd,
    environment: PathBuf,
    overlay: BTreeSet<PathBuf>,
}

impl CheckedCheckout {
    fn refuse_environment_alias(&self, parts: &[PackPart<'_>]) -> Result<(), Failure> {
        match fs::metadata(self.worktree_path.join(&self.environment)) {
            Ok(meta)
                if parts
                    .iter()
                    .flat_map(|part| &part.entries)
                    .any(|item| item.dev == meta.dev() && item.ino == meta.ino()) =>
            {
                Err(pack_failed(
                    "an archived path aliases the excluded environment",
                ))
            }
            Ok(_) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(pack_failed("cannot verify the excluded environment")),
        }
    }

    fn confirm(&self) -> Result<(), Failure> {
        let marker = open_directory(&self.worktree_path)?;
        if held_inode(&marker)? != self.worktree_identity {
            return Err(pack_failed("the checkout directory was replaced"));
        }
        let current = if let Some(expected_git) = &self.git {
            let directory = control_path(&marker, ".git", "gitdir: ", &self.worktree_path)?;
            if directory != self.git_path {
                return Err(pack_failed("the checkout moved to another Git directory"));
            }
            let git = open_directory(&self.git_path)?;
            if held_inode(&git)? != held_inode(expected_git)?
                || control_path(&git, "commondir", "", &self.git_path)? != self.common_path
                || control_path(&git, "gitdir", "", &self.git_path)?
                    != self.worktree_path.join(".git")
                || overlay_paths(&self.git_path)? != self.overlay
            {
                return Err(pack_failed("the linked Git layout changed"));
            }
            open_directory(&self.common_path)?
        } else {
            let current = open_directory(&self.common_path)?;
            let worktrees = self.common_path.join("worktrees");
            match fs::read_dir(worktrees) {
                Ok(mut entries) => {
                    if entries.next().is_some() {
                        return Err(pack_failed("the checkout owns other worktrees"));
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(pack_failed(error.to_string())),
            }
            current
        };
        if held_inode(&current)? != held_inode(&self.common)? {
            return Err(pack_failed("the common Git directory was replaced"));
        }
        absent_path(&self.common_path.join("objects/info/alternates"))
    }
}

fn open_checkout(
    system: &impl System,
    checked: &Checked,
    source: &str,
    input: &CheckoutInput,
) -> Result<CheckedCheckout, Failure> {
    if !absolute(&input.git_dir)
        || !absolute(&input.common_dir)
        || input.environment.as_os_str().is_empty()
        || !input
            .environment
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
        || input.environment.starts_with(".git")
    {
        return Err(invalid("checkout archive paths"));
    }
    let worktree_path =
        fs::canonicalize(system.path(source)).map_err(|error| pack_failed(error.to_string()))?;
    let git_path = anchor(&system.path(&input.git_dir))?;
    let common_path = anchor(&system.path(&input.common_dir))?;
    let common = open_directory(&common_path)?;
    refuse_opened(&common, &checked.archive, &checked.archive_name)?;
    let (git, overlay) = if git_path == common_path {
        if common_path != worktree_path.join(".git") {
            return Err(pack_failed(
                "the common Git directory does not belong to the checkout",
            ));
        }
        (None, BTreeSet::new())
    } else {
        if git_path.parent() != Some(common_path.join("worktrees").as_path()) {
            return Err(pack_failed(
                "the admitted Git directory is not a linked worktree",
            ));
        }
        let git = open_directory(&git_path)?;
        refuse_opened(&git, &checked.archive, &checked.archive_name)?;
        (Some(git), overlay_paths(&git_path)?)
    };
    let worktree_identity = held_inode(&checked.source)?;
    if (input.identity.device, input.identity.inode) != worktree_identity {
        return Err(pack_failed("the checkout identity changed"));
    }
    let checkout = CheckedCheckout {
        worktree_path,
        worktree_identity,
        git_path,
        common_path,
        git,
        common,
        environment: input.environment.clone(),
        overlay,
    };
    checkout.confirm()?;
    Ok(checkout)
}

fn control_path(root: &OwnedFd, file: &str, prefix: &str, base: &Path) -> Result<PathBuf, Failure> {
    let mut value = String::new();
    let file = File::from(
        rustix::fs::openat(
            root,
            file,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .map_err(|_| pack_failed("cannot open the Git layout"))?,
    );
    if !file
        .metadata()
        .map_err(|error| pack_failed(error.to_string()))?
        .is_file()
    {
        return Err(pack_failed("the Git layout control is not a regular file"));
    }
    file.take(8193)
        .read_to_string(&mut value)
        .map_err(|_| pack_failed("cannot read the Git layout"))?;
    let value = value
        .strip_prefix(prefix)
        .and_then(|path| path.strip_suffix('\n'))
        .filter(|path| !path.is_empty() && path.len() < 8192 && !path.contains('\n'))
        .ok_or_else(|| pack_failed("the Git layout control is malformed"))?;
    fs::canonicalize(base.join(value))
        .map_err(|_| pack_failed("the admitted Git path no longer resolves"))
}

fn overlay_paths(git: &Path) -> Result<BTreeSet<PathBuf>, Failure> {
    let mut paths = BTreeSet::new();
    for name in WORKTREE_OVERLAY {
        match fs::symlink_metadata(git.join(name)) {
            Ok(meta) if meta.is_file() => {
                paths.insert(PathBuf::from(name));
            }
            Ok(_) => return Err(pack_failed("a linked Git control is not a regular file")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(pack_failed(error.to_string())),
        }
    }
    Ok(paths)
}

fn absent_path(path: &Path) -> Result<(), Failure> {
    match fs::symlink_metadata(path) {
        Ok(_) => Err(pack_failed("the Git object store uses alternates")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(pack_failed(error.to_string())),
    }
}

#[derive(Clone, Copy)]
enum Include<'a> {
    All,
    Checkout(&'a Path),
    Common(&'a BTreeSet<PathBuf>),
    Exact(&'a BTreeSet<PathBuf>),
}

impl Include<'_> {
    fn descends(self, path: &Path) -> bool {
        match self {
            Self::All => true,
            Self::Checkout(environment) => {
                !path.starts_with(".git") && !path.starts_with(environment)
            }
            Self::Common(overlay) => {
                !["worktrees", "commondir", "gitdir", "config.worktree"]
                    .iter()
                    .any(|name| path.starts_with(name))
                    && !path
                        .file_name()
                        .is_some_and(|name| name.as_bytes().ends_with(b".lock"))
                    && !overlay.contains(path)
            }
            Self::Exact(files) => files.iter().any(|file| file.starts_with(path)),
        }
    }

    fn includes(self, path: &Path) -> bool {
        match self {
            Self::Exact(files) => files.contains(path),
            _ => self.descends(path),
        }
    }
}

struct PackPart<'a> {
    root: &'a OwnedFd,
    prefix: &'static str,
    include: Include<'a>,
    entries: Vec<Listed>,
}

impl<'a> PackPart<'a> {
    fn new(root: &'a OwnedFd, prefix: &'static str, include: Include<'a>) -> Result<Self, Failure> {
        let entries = list_tree(root, include)?;
        if matches!(include, Include::Exact(paths) if paths.len() != entries.len()) {
            return Err(pack_failed("the linked Git overlay could not be read"));
        }
        Ok(Self {
            root,
            prefix,
            include,
            entries,
        })
    }
}

/// One path in the source tree, relative to the source directory.
#[derive(PartialEq, Eq)]
struct Listed {
    rel: PathBuf,
    kind: ListedKind,
    mode: u32,
    dev: u64,
    ino: u64,
    len: u64,
    mtime: (i64, u64),
    ctime: (i64, u64),
}

#[derive(PartialEq, Eq)]
enum ListedKind {
    File,
    Dir,
    Symlink(PathBuf),
}

/// Identity of one opened inode, including the change times a later read must still see.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Identity {
    dev: u64,
    ino: u64,
    len: u64,
    mode: u32,
    mtime: (i64, u64),
    ctime: (i64, u64),
}

/// The source directory and the archive parent. The overlap proof has accepted these handles.
struct Checked {
    source: OwnedFd,
    archive: OwnedFd,
    archive_name: OsString,
}

struct PackScratch {
    dir: OwnedFd,
    name: OsString,
    file: File,
    armed: bool,
}

impl PackScratch {
    fn create(dir: &OwnedFd, archive_name: &OsStr) -> Result<Self, Failure> {
        let (name, file) = scratch_file(dir, archive_name)?;
        let dir = dir
            .try_clone()
            .map_err(|error| pack_failed(error.to_string()))?;
        Ok(Self {
            dir,
            name,
            file,
            armed: true,
        })
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PackScratch {
    fn drop(&mut self) {
        if self.armed {
            let _ = rustix::fs::unlinkat(&self.dir, &self.name, AtFlags::empty());
        }
    }
}

/// The path with its parent resolved. The final component is not followed.
fn anchor(path: &Path) -> Result<PathBuf, Failure> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| failed("the path has no parent"))?;
    let name = path
        .file_name()
        .ok_or_else(|| failed("the path has no name"))?;
    let resolved = match fs::canonicalize(parent) {
        Ok(resolved) => resolved,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(failed("a parent directory is missing"))
        }
        Err(error) => return Err(failed(error.to_string())),
    };
    Ok(resolved.join(name))
}

/// Opens the source directory and the archive parent. The source is opened first. A directory
/// replaced before the archive parent is opened is refused, and the overlap proof then runs on
/// the handles listing and publication hold, before the scratch file is created.
fn open_checked(source: &Path, archive: &Path) -> Result<Checked, Failure> {
    require_dir(source, "the source")?;
    let parent = archive
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .ok_or_else(|| pack_failed("the archive has no parent"))?;
    require_dir(parent, "the parent of the archive")?;
    let source_at = anchor(source)?;
    let archive_at = anchor(archive)?;
    let parent_at = archive_at
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .ok_or_else(|| pack_failed("the archive has no parent"))?;
    let name = archive_at
        .file_name()
        .ok_or_else(|| pack_failed("the archive has no name"))?
        .to_os_string();
    let source_id = inode_of(&source_at)?;
    let parent_id = inode_of(parent_at)?;
    let source_dir = open_directory(&source_at)?;
    #[cfg(test)]
    note_acquiring()?;
    let archive_dir = open_directory(parent_at)?;
    if held_inode(&source_dir)? != source_id || held_inode(&archive_dir)? != parent_id {
        return Err(pack_failed("a directory changed while it was opened"));
    }
    refuse_opened(&source_dir, &archive_dir, &name)?;
    Ok(Checked {
        source: source_dir,
        archive: archive_dir,
        archive_name: name,
    })
}

/// The opened source and archive parent share a tree, or the archive name is the source itself.
/// A hidden mount stays the unpack error, because that path cannot be proved disjoint either.
fn refuse_opened(source: &OwnedFd, parent: &OwnedFd, name: &OsStr) -> Result<(), Failure> {
    let mounts = load_mounts()?;
    let source_id = proof_inode(source)?;
    if holds_opened(parent, source_id, &mounts)? || names_source(parent, name, source_id)? {
        return Err(invalid("the archive sits inside the source"));
    }
    Ok(())
}

fn names_source(parent: &OwnedFd, name: &OsStr, source: (u64, u64)) -> Result<bool, Failure> {
    match rustix::fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => Ok((stat.st_dev, stat.st_ino) == source),
        Err(rustix::io::Errno::NOENT) => Ok(false),
        Err(error) => Err(pack_failed(error.to_string())),
    }
}

fn inode_of(path: &Path) -> Result<(u64, u64), Failure> {
    let meta = fs::symlink_metadata(path).map_err(|error| pack_failed(error.to_string()))?;
    if !meta.is_dir() {
        return Err(pack_failed(format!(
            "{} is not a directory",
            path.display()
        )));
    }
    Ok((meta.dev(), meta.ino()))
}

fn held_inode(fd: &OwnedFd) -> Result<(u64, u64), Failure> {
    let stat = rustix::fs::fstat(fd).map_err(|error| pack_failed(error.to_string()))?;
    Ok((stat.st_dev, stat.st_ino))
}

fn open_directory(path: &Path) -> Result<OwnedFd, Failure> {
    rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| pack_failed(error.to_string()))
}

fn scratch_file(dir: &OwnedFd, archive_name: &OsStr) -> Result<(OsString, File), Failure> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let stem = archive_name.to_string_lossy();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.subsec_nanos());
    for _ in 0..64 {
        let count = COUNTER.fetch_add(1, Ordering::Relaxed);
        let name = format!(
            ".{stem}.archive-{}-{nanos:08x}{count:04x}",
            std::process::id()
        );
        match rustix::fs::openat(
            dir,
            name.as_str(),
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        ) {
            Ok(fd) => return Ok((OsString::from(name), File::from(fd))),
            Err(rustix::io::Errno::EXIST) => {}
            Err(error) => return Err(pack_failed(error.to_string())),
        }
    }
    Err(pack_failed("no free scratch name"))
}

fn mode_bits(value: &str) -> Result<u32, Failure> {
    if value.len() == 4
        && value.starts_with('0')
        && value.bytes().all(|byte| matches!(byte, b'0'..=b'7'))
    {
        u32::from_str_radix(value, 8).map_err(|_| invalid("mode"))
    } else {
        Err(invalid("mode"))
    }
}

fn require_dir(path: &Path, name: &str) -> Result<(), Failure> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(pack_failed(format!("{name} is a link"))),
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => Err(pack_failed(format!("{name} is not a directory"))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Err(pack_failed(format!("{name} is missing")))
        }
        Err(error) => Err(pack_failed(error.to_string())),
    }
}

fn list_tree(root: &OwnedFd, include: Include<'_>) -> Result<Vec<Listed>, Failure> {
    let mut listed = Vec::new();
    let mut bytes = 0u64;
    list_dir(root, Path::new(""), &mut listed, &mut bytes, 0, include)?;
    Ok(listed)
}

fn list_dir(
    dir: &OwnedFd,
    rel: &Path,
    listed: &mut Vec<Listed>,
    bytes: &mut u64,
    pending: usize,
    include: Include<'_>,
) -> Result<(), Failure> {
    let names = entry_names(dir, rel, listed.len() + pending, include)?;
    for (index, name) in names.iter().enumerate() {
        let child = child_of(rel, name)?;
        let stat = rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|error| pack_failed(format!("{}: {error}", child.display())))?;
        let kind = classify_listed(dir, name, &child, &stat)?;
        let id = Identity::from_stat(&stat)?;
        if matches!(kind, ListedKind::File) {
            account(bytes, id.len)?;
        }
        let descend = matches!(kind, ListedKind::Dir);
        if include.includes(&child) {
            listed.push(Listed {
                rel: child.clone(),
                kind,
                mode: id.mode,
                dev: id.dev,
                ino: id.ino,
                len: id.len,
                mtime: id.mtime,
                ctime: id.ctime,
            });
        }
        if descend {
            let child_dir = rustix::fs::openat(
                dir,
                name,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|error| pack_failed(format!("{}: {error}", child.display())))?;
            let waiting = names.len() - index - 1;
            list_dir(&child_dir, &child, listed, bytes, waiting, include)?;
        }
    }
    Ok(())
}

/// Names in `dir`, sorted. `already` is the entries already chosen plus names still waiting in
/// outer directories. The next name past the budget is refused before the rest of the directory
/// is read.
fn entry_names(
    dir: &OwnedFd,
    rel: &Path,
    already: usize,
    include: Include<'_>,
) -> Result<Vec<OsString>, Failure> {
    let mut names = Vec::new();
    let limit = entry_limit();
    let mut entries =
        Dir::read_from(dir).map_err(|error| pack_failed(format!("{}: {error}", rel.display())))?;
    while let Some(entry) = entries.read() {
        let entry = entry.map_err(|error| pack_failed(error.to_string()))?;
        let bytes = entry.file_name().to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        let name = OsStr::from_bytes(bytes);
        if !include.descends(&rel.join(name)) {
            continue;
        }
        #[cfg(test)]
        NAMES_READ.with(|cell| cell.set(cell.get().saturating_add(1)));
        if already + names.len() >= limit {
            return Err(refused("the archive has too many entries"));
        }
        names.push(name.to_os_string());
    }
    names.sort();
    Ok(names)
}

fn entry_limit() -> usize {
    #[cfg(test)]
    {
        ENTRY_BUDGET.with(Cell::get)
    }
    #[cfg(not(test))]
    MAX_ENTRIES
}

fn child_of(rel: &Path, name: &OsStr) -> Result<PathBuf, Failure> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 255 || bytes.contains(&b'\n') || bytes.contains(&0) {
        return Err(refused("a path component is not a plain name"));
    }
    let child = if rel.as_os_str().is_empty() {
        PathBuf::from(name)
    } else {
        rel.join(name)
    };
    if child.as_os_str().len() > 4096 {
        return Err(refused("an entry path is too long"));
    }
    Ok(child)
}

fn classify_listed(
    dir: &OwnedFd,
    name: &OsStr,
    child: &Path,
    stat: &rustix::fs::Stat,
) -> Result<ListedKind, Failure> {
    let kind = FileType::from_raw_mode(stat.st_mode);
    if kind.is_symlink() {
        let target = rustix::fs::readlinkat(dir, name, Vec::new())
            .map_err(|error| pack_failed(format!("{}: {error}", child.display())))?;
        return Ok(ListedKind::Symlink(PathBuf::from(OsStr::from_bytes(
            target.to_bytes(),
        ))));
    }
    if kind.is_dir() {
        return Ok(ListedKind::Dir);
    }
    if kind.is_file() {
        return Ok(ListedKind::File);
    }
    Err(refused(format!(
        "{} is not a file, directory or link",
        child.display()
    )))
}

fn file_len(size: i64) -> Result<u64, Failure> {
    u64::try_from(size).map_err(|_| pack_failed("a file length is negative"))
}

fn fill(file: &mut File, format: Format, parts: &[PackPart<'_>]) -> Result<(), Failure> {
    match format {
        Format::Tar => {
            write_tar(file, parts)?;
            Ok(())
        }
        Format::TarGz => {
            let encoder = flate2::GzBuilder::new()
                .mtime(0)
                .write(file, flate2::Compression::default());
            let encoder = write_tar(encoder, parts)?;
            encoder
                .finish()
                .map_err(|error| pack_failed(error.to_string()))?;
            Ok(())
        }
    }
}

fn write_tar<W: Write>(writer: W, parts: &[PackPart<'_>]) -> Result<W, Failure> {
    let mut builder = tar::Builder::new(writer);
    let mut first: BTreeMap<(u64, u64), PathBuf> = BTreeMap::new();
    for part in parts {
        if matches!(part.include, Include::Common(_)) {
            let stat =
                rustix::fs::fstat(part.root).map_err(|error| pack_failed(error.to_string()))?;
            append_empty(
                &mut builder,
                Path::new(part.prefix),
                stat.st_mode & MODE_BITS,
                tar::EntryType::Directory,
            )?;
        }
        for item in &part.entries {
            let path = Path::new(part.prefix).join(&item.rel);
            match &item.kind {
                ListedKind::File => {
                    if let Some(target) = first.get(&(item.dev, item.ino)).cloned() {
                        append_link(
                            &mut builder,
                            &path,
                            &target,
                            item.mode,
                            tar::EntryType::Link,
                        )?;
                    } else {
                        append_file(&mut builder, part.root, item, &path)?;
                        first.insert((item.dev, item.ino), path);
                    }
                }
                ListedKind::Dir => {
                    append_empty(&mut builder, &path, item.mode, tar::EntryType::Directory)?;
                }
                ListedKind::Symlink(target) => append_link(
                    &mut builder,
                    &path,
                    target,
                    item.mode,
                    tar::EntryType::Symlink,
                )?,
            }
        }
    }
    builder
        .into_inner()
        .map_err(|error| pack_failed(error.to_string()))
}

fn append_file<W: Write>(
    builder: &mut tar::Builder<W>,
    root: &OwnedFd,
    item: &Listed,
    path: &Path,
) -> Result<(), Failure> {
    let mut file = open_listed(root, &item.rel)?;
    let expect = identity_of(&file)?;
    if !expect.matches(item) {
        return Err(changed(&item.rel));
    }
    let mut header = plain_header(item.mode, item.len, tar::EntryType::Regular);
    let mut source = StableRead {
        file: &mut file,
        rel: &item.rel,
        expect,
        read: 0,
        finished: false,
    };
    builder
        .append_data(&mut header, path, &mut source)
        .map_err(|error| pack_failed(error.to_string()))?;
    Ok(())
}

/// Bytes of one opened file. Each read checks that inode again, so growth is not cut to the
/// listed length and an in-place edit is not stored as a valid archive.
struct StableRead<'a> {
    file: &'a mut File,
    rel: &'a Path,
    expect: Identity,
    read: u64,
    finished: bool,
}

impl Read for StableRead<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.finished {
            return Ok(0);
        }
        if self.read == self.expect.len {
            let mut extra = [0u8; 1];
            let more = self
                .file
                .read(&mut extra)
                .map_err(|error| self.wrapped(&error))?;
            self.recheck()?;
            if more != 0 {
                return Err(self.changed());
            }
            self.finished = true;
            return Ok(0);
        }
        let cap = usize::try_from(self.expect.len - self.read)
            .unwrap_or(usize::MAX)
            .min(buf.len());
        let n = self
            .file
            .read(&mut buf[..cap])
            .map_err(|error| self.wrapped(&error))?;
        #[cfg(test)]
        if n > 0 {
            note_during_read()?;
        }
        self.recheck()?;
        if n == 0 {
            return Err(self.changed());
        }
        self.read += u64::try_from(n).map_err(io::Error::other)?;
        Ok(n)
    }
}

impl StableRead<'_> {
    fn recheck(&self) -> io::Result<()> {
        let now = identity_of(self.file).map_err(|error| io::Error::other(error.detail))?;
        if now != self.expect {
            return Err(self.changed());
        }
        Ok(())
    }

    fn changed(&self) -> io::Error {
        io::Error::other(format!(
            "{} changed while it was packed",
            self.rel.display()
        ))
    }

    fn wrapped(&self, error: &io::Error) -> io::Error {
        io::Error::other(format!("{}: {error}", self.rel.display()))
    }
}

impl Identity {
    fn from_stat(stat: &rustix::fs::Stat) -> Result<Self, Failure> {
        Ok(Self {
            dev: stat.st_dev,
            ino: stat.st_ino,
            len: file_len(stat.st_size)?,
            mode: stat.st_mode & MODE_BITS,
            mtime: (stat.st_mtime, stat.st_mtime_nsec),
            ctime: (stat.st_ctime, stat.st_ctime_nsec),
        })
    }

    fn matches(&self, item: &Listed) -> bool {
        self.dev == item.dev
            && self.ino == item.ino
            && self.len == item.len
            && self.mode == item.mode
            && self.mtime == item.mtime
            && self.ctime == item.ctime
    }
}

fn identity_of(file: &File) -> Result<Identity, Failure> {
    let stat = rustix::fs::fstat(file).map_err(|error| pack_failed(error.to_string()))?;
    Identity::from_stat(&stat)
}

fn changed(rel: &Path) -> Failure {
    pack_failed(format!("{} changed while it was packed", rel.display()))
}

/// The packed listing must still be the source: names, kinds, inodes and change times. Drift
/// leaves the destination untouched, and the scratch file is dropped with this error.
fn confirm_source(root: &OwnedFd, listed: &[Listed], include: Include<'_>) -> Result<(), Failure> {
    let again = list_tree(root, include)?;
    if again.len() != listed.len() {
        return Err(pack_failed("the source changed while it was packed"));
    }
    for (before, after) in listed.iter().zip(&again) {
        if before != after {
            return Err(changed(&before.rel));
        }
    }
    Ok(())
}

fn append_empty<W: Write>(
    builder: &mut tar::Builder<W>,
    rel: &Path,
    mode: u32,
    kind: tar::EntryType,
) -> Result<(), Failure> {
    let mut header = plain_header(mode, 0, kind);
    builder
        .append_data(&mut header, rel, io::empty())
        .map_err(|error| pack_failed(format!("{}: {error}", rel.display())))
}

fn append_link<W: Write>(
    builder: &mut tar::Builder<W>,
    rel: &Path,
    target: &Path,
    mode: u32,
    kind: tar::EntryType,
) -> Result<(), Failure> {
    let mut header = plain_header(mode, 0, kind);
    builder
        .append_link(&mut header, rel, target)
        .map_err(|error| pack_failed(format!("{}: {error}", rel.display())))
}

fn plain_header(mode: u32, len: u64, kind: tar::EntryType) -> tar::Header {
    let mut header = tar::Header::new_gnu();
    header.set_mode(mode);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    header.set_size(len);
    header.set_entry_type(kind);
    header
}

fn place_archive(
    checked: &Checked,
    scratch: &PackScratch,
    digest: &str,
    mode: u32,
) -> Result<u32, Failure> {
    let dir = &checked.archive;
    if let Some(mut existing) = open_archive_file(dir, &checked.archive_name)? {
        let held = hash_file(&mut existing).map_err(|error| pack_failed(error.to_string()))?;
        let exact = rustix::fs::fstat(&existing)
            .map_err(|error| pack_failed(error.to_string()))?
            .st_mode
            & COMPARE_MODE;
        if held == digest && exact == mode {
            rustix::fs::unlinkat(dir, &scratch.name, AtFlags::empty())
                .map_err(|error| pack_failed(error.to_string()))?;
            return Ok(0);
        }
    }
    set_mode_fd(&scratch.file, mode)?;
    rustix::fs::renameat(dir, &scratch.name, dir, &checked.archive_name)
        .map_err(|error| pack_failed(format!("rename: {error}")))?;
    Ok(1)
}

/// The plain file at `name` in `dir`, or `None` when that name is absent.
fn open_archive_file(dir: &OwnedFd, name: &OsStr) -> Result<Option<File>, Failure> {
    match rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(error) => return Err(pack_failed(error.to_string())),
        Ok(stat) => {
            let kind = FileType::from_raw_mode(stat.st_mode);
            if kind.is_symlink() {
                return Err(pack_failed("the archive is a link"));
            }
            if !kind.is_file() {
                return Err(pack_failed("the archive is not a file"));
            }
        }
    }
    let fd = rustix::fs::openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| {
        if error == rustix::io::Errno::LOOP {
            pack_failed("the archive is a link")
        } else {
            pack_failed(error.to_string())
        }
    })?;
    Ok(Some(File::from(fd)))
}

fn open_published(dir: &OwnedFd, name: &OsStr) -> Result<File, Failure> {
    open_archive_file(dir, name)?.ok_or_else(|| pack_failed("the archive is missing"))
}

fn open_listed(root: &OwnedFd, rel: &Path) -> Result<File, Failure> {
    let mut at = root
        .try_clone()
        .map_err(|error| pack_failed(error.to_string()))?;
    let parts: Vec<_> = rel.components().collect();
    let Some((leaf, parents)) = parts.split_last() else {
        return Err(pack_failed("an entry has no name"));
    };
    for parent in parents {
        let Component::Normal(parent) = parent else {
            return Err(pack_failed(format!(
                "{} is not a plain name",
                rel.display()
            )));
        };
        at = rustix::fs::openat(
            &at,
            *parent,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| pack_failed(format!("{}: {error}", rel.display())))?;
    }
    let Component::Normal(leaf) = leaf else {
        return Err(pack_failed(format!(
            "{} is not a plain name",
            rel.display()
        )));
    };
    let fd = rustix::fs::openat(
        &at,
        *leaf,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| pack_failed(format!("{}: {error}", rel.display())))?;
    Ok(File::from(fd))
}

fn set_mode_fd(file: &File, mode: u32) -> Result<(), Failure> {
    let held = rustix::fs::fstat(file).map_err(|error| pack_failed(error.to_string()))?;
    if held.st_mode & COMPARE_MODE != mode {
        rustix::fs::fchmod(file, Mode::from_raw_mode(mode))
            .map_err(|error| pack_failed(error.to_string()))?;
    }
    Ok(())
}

fn pack_failed(detail: impl Into<String>) -> Failure {
    Failure::new("archive.pack_failed", detail)
}

/// The archive named in `dir`, opened without following a link. A file bind is opened, and its
/// mount is part of the disjointness proof.
fn open_archive_at(dir: &OwnedFd, name: &OsStr) -> Result<File, Failure> {
    let stat = match rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(Errno::NOENT) => return Err(failed("the archive is missing")),
        Err(error) => return Err(failed(error.to_string())),
    };
    let kind = FileType::from_raw_mode(stat.st_mode);
    if kind == FileType::Symlink {
        return Err(failed("the archive is a link"));
    }
    if kind != FileType::RegularFile {
        return Err(failed("the archive is not a file"));
    }
    let fd = rustix::fs::openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| {
        if error == Errno::LOOP {
            failed("the archive is a link")
        } else {
            failed(error.to_string())
        }
    })?;
    let held = rustix::fs::fstat(&fd).map_err(|error| failed(error.to_string()))?;
    if (held.st_dev, held.st_ino) != (stat.st_dev, stat.st_ino) {
        return Err(failed("the archive changed while it was opened"));
    }
    if FileType::from_raw_mode(held.st_mode) != FileType::RegularFile {
        return Err(failed("the archive is not a file"));
    }
    Ok(File::from(fd))
}

fn copy_hashed(source: &mut File, dest: &mut File) -> io::Result<String> {
    let mut hasher = Sha256::new();
    let mut buf = [0u8; CHUNK];
    loop {
        let count = source.read(&mut buf)?;
        if count == 0 {
            break;
        }
        hasher.update(&buf[..count]);
        dest.write_all(&buf[..count])?;
    }
    Ok(hex(&hasher.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut text, byte| {
            let _ = write!(text, "{byte:02x}");
            text
        })
}

fn manifest(file: &mut File, format: Format) -> Result<BTreeMap<PathBuf, Node>, Failure> {
    let want = finish(read_entries(file, format, None)?)?;
    validate_links(&want)?;
    Ok(want)
}

/// `None` when `dest` already holds `want`. `Some` is how a differing or absent destination is replaced.
fn disposition(
    parent: &OwnedFd,
    name: &OsStr,
    want: &BTreeMap<PathBuf, Node>,
    owner: Ids,
) -> Result<Option<Place>, Failure> {
    match rustix::fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::Directory => {
            let dir = open_dir(parent, name).map_err(|error| failed(error.to_string()))?;
            if agrees_as(&dir, want, owner)? {
                Ok(None)
            } else {
                Ok(Some(Place::Exchange))
            }
        }
        Ok(_) => Err(failed("the destination is not a directory")),
        Err(Errno::NOENT) => Ok(Some(Place::Create)),
        Err(error) => Err(failed(error.to_string())),
    }
}

fn install(
    parent: &OwnedFd,
    dest_name: &OsStr,
    place: Place,
    file: &mut File,
    format: Format,
    want: &BTreeMap<PathBuf, Node>,
    publication: (Option<Ids>, impl Fn() -> Result<(), Failure>),
) -> Result<(u64, u64), Failure> {
    let (owner, unchanged) = publication;
    #[cfg(test)]
    relocate_parent()?;
    let mut private = owner
        .is_some()
        .then(|| Stage::create(parent, dest_name))
        .transpose()?;
    let mut stage = Stage::create(
        private.as_ref().map_or(parent, |folder| &folder.dir),
        dest_name,
    )?;
    let written = finish(read_entries(file, format, Some(&stage.dir))?)?;
    if written != *want {
        return Err(failed("the snapshot did not yield the same manifest"));
    }
    let owner = match owner {
        Some(owner) => {
            set_tree_owner(&stage.dir, owner)?;
            owner
        }
        None => default_ids(),
    };
    rustix::fs::fchmod(&stage.dir, Mode::from_raw_mode(owner.mode))
        .map_err(|error| failed(error.to_string()))?;
    if !agrees_as(&stage.dir, want, owner)? {
        return Err(failed("the stage does not match the archive"));
    }
    sync_tree(&stage.dir)?;
    let identity = held_inode(&stage.dir)?;
    unchanged()?;
    if let Place::ExchangeEmpty(previous) = place {
        if empty_identity(parent, dest_name)? != previous {
            return Err(failed("the empty destination changed before publication"));
        }
    }
    publish(parent, &stage, dest_name, place)?;
    let verify = || {
        if let Place::ExchangeEmpty(previous) = place {
            if empty_identity(&stage.parent, &stage.name)? != previous {
                return Err(failed("the empty destination changed during publication"));
            }
        }
        confirm(parent, dest_name, want, owner, identity)?;
        unchanged()
    };
    if let Err(error) = verify() {
        if !matches!(directory_at(parent, dest_name), Ok(Some(found)) if found == identity) {
            stage.disarm();
            if let Some(private) = &mut private {
                private.disarm();
            }
            return Err(Failure::new(
                "archive.restore_failed",
                "the published directory was replaced",
            ));
        }
        let error = restore_after(parent, &mut stage, dest_name, place, error);
        if error.code == "archive.restore_failed" {
            if let Some(private) = &mut private {
                private.disarm();
            }
        }
        return Err(error);
    }
    stage.disarm();
    match place {
        Place::Create => {}
        Place::Exchange => remove_previous(&stage.parent, &stage.name)?,
        Place::ExchangeEmpty(_) => {
            if let Err(error) = rustix::fs::unlinkat(&stage.parent, &stage.name, AtFlags::REMOVEDIR) {
                if let Some(private) = &mut private {
                    private.disarm();
                }
                return Err(Failure::new("archive.cleanup_failed", error.to_string()));
            }
        }
    }
    Ok(identity)
}

fn set_tree_owner(dir: &OwnedFd, owner: Ids) -> Result<(), Failure> {
    let uid = rustix::process::Uid::from_raw(owner.uid);
    let gid = rustix::process::Gid::from_raw(owner.gid);
    for name in list_names(dir).map_err(|error| failed(error.to_string()))? {
        let stat = rustix::fs::statat(dir, &name, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|error| failed(error.to_string()))?;
        if FileType::from_raw_mode(stat.st_mode).is_dir() {
            let child = open_dir(dir, &name).map_err(|error| failed(error.to_string()))?;
            set_tree_owner(&child, owner)?;
        } else {
            rustix::fs::chownat(dir, &name, Some(uid), Some(gid), AtFlags::SYMLINK_NOFOLLOW)
                .map_err(|error| failed(error.to_string()))?;
        }
    }
    rustix::fs::fchown(dir, Some(uid), Some(gid)).map_err(|error| failed(error.to_string()))
}

fn confirm(
    parent: &OwnedFd,
    name: &OsStr,
    want: &BTreeMap<PathBuf, Node>,
    owner: Ids,
    identity: (u64, u64),
) -> Result<(), Failure> {
    #[cfg(test)]
    if fault_is(Fault::BeforeCommit) {
        return Err(failed("the read-back was interrupted"));
    }
    let dir = open_dir(parent, name).map_err(|error| failed(error.to_string()))?;
    if held_inode(&dir)? != identity || !agrees_as(&dir, want, owner)? {
        return Err(failed("the destination read-back differs"));
    }
    rustix::fs::fsync(parent).map_err(|error| failed(error.to_string()))
}

/// Transfer the validated entries while the root still has its private executor-owned mode.
fn restore_after(
    parent: &OwnedFd,
    stage: &mut Stage,
    dest: &OsStr,
    place: Place,
    error: Failure,
) -> Failure {
    match undo(parent, stage, dest, place) {
        Ok(()) => error,
        Err(Undo::Kept(detail)) => {
            // The reverse exchange failed. The stage name still holds the previous tree, and
            // dropping an armed stage would delete that recovery copy.
            stage.disarm();
            Failure::new(
                "archive.restore_failed",
                format!(
                    "{}; {detail}; the previous tree remains at {}",
                    error.detail,
                    stage.name.to_string_lossy()
                ),
            )
        }
        Err(Undo::Lost(detail)) => Failure::new(
            "archive.restore_failed",
            format!("{}; {detail}", error.detail),
        ),
    }
}

fn publish(parent: &OwnedFd, stage: &Stage, dest: &OsStr, place: Place) -> Result<(), Failure> {
    match place {
        Place::Create => rustix::fs::renameat_with(
            &stage.parent,
            &stage.name,
            parent,
            dest,
            RenameFlags::NOREPLACE,
        )
        .map_err(|error| failed(format!("rename: {error}"))),
        Place::Exchange | Place::ExchangeEmpty(_) => exchange(&stage.parent, &stage.name, parent, dest),
    }
}

/// Why putting the previous tree back failed. `Kept` means that tree is still at the stage name.
enum Undo {
    Kept(String),
    Lost(String),
}

fn undo(parent: &OwnedFd, stage: &Stage, dest: &OsStr, place: Place) -> Result<(), Undo> {
    match place {
        Place::Create => {
            remove_tree(parent, dest).map_err(|error| Undo::Lost(format!("restore: {error}")))?;
        }
        Place::Exchange | Place::ExchangeEmpty(_) => {
            exchange(&stage.parent, &stage.name, parent, dest).map_err(|error| Undo::Kept(error.detail))?;
        }
    }
    rustix::fs::fsync(parent).map_err(|error| Undo::Lost(format!("restore: {error}")))?;
    Ok(())
}

fn exchange(left_parent: &OwnedFd, left: &OsStr, right_parent: &OwnedFd, right: &OsStr) -> Result<(), Failure> {
    #[cfg(test)]
    if block_reverse_exchange() {
        return Err(failed("exchange: the reverse exchange was interrupted"));
    }
    rustix::fs::renameat_with(left_parent, left, right_parent, right, RenameFlags::EXCHANGE)
        .map_err(|error| failed(format!("exchange: {error}")))
}

fn remove_previous(parent: &OwnedFd, name: &OsStr) -> Result<(), Failure> {
    #[cfg(test)]
    if fault_is(Fault::Cleanup) {
        return Err(Failure::new(
            "archive.cleanup_failed",
            "the previous tree could not be removed: the cleanup was interrupted",
        ));
    }
    remove_tree(parent, name).map_err(|error| {
        Failure::new(
            "archive.cleanup_failed",
            format!("the previous tree could not be removed: {error}"),
        )
    })?;
    rustix::fs::fsync(parent).map_err(|error| {
        Failure::new(
            "archive.cleanup_failed",
            format!("the previous tree was removed but the parent could not be synced: {error}"),
        )
    })
}

fn open_dir(dir: &OwnedFd, name: &OsStr) -> Result<OwnedFd, Errno> {
    rustix::fs::openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
}

fn create_file(parent: &OwnedFd, hint: &OsStr, tag: &str) -> Result<(OsString, File), Failure> {
    for _ in 0..64 {
        let name = scratch_name(hint, tag);
        match rustix::fs::openat(
            parent,
            &name,
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        ) {
            Ok(fd) => return Ok((name, File::from(fd))),
            Err(Errno::EXIST) => {}
            Err(error) => return Err(failed(error.to_string())),
        }
    }
    Err(failed("no free scratch name"))
}

fn scratch_name(hint: &OsStr, tag: &str) -> OsString {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let name = hint.to_string_lossy();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.subsec_nanos());
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    OsString::from(format!(".{name}.{tag}-{pid}-{nanos:08x}{count:04x}"))
}

fn list_names(dir: &OwnedFd) -> io::Result<Vec<OsString>> {
    let mut names = Vec::new();
    for entry in rustix::fs::Dir::read_from(dir)? {
        let entry = entry?;
        let bytes = entry.file_name().to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        names.push(OsString::from(OsStr::from_bytes(bytes)));
    }
    Ok(names)
}

fn remove_tree(parent: &OwnedFd, name: &OsStr) -> io::Result<()> {
    let dir = open_dir(parent, name)?;
    clear_dir(&dir)?;
    rustix::fs::unlinkat(parent, name, AtFlags::REMOVEDIR)?;
    Ok(())
}

fn clear_dir(dir: &OwnedFd) -> io::Result<()> {
    for name in list_names(dir)? {
        match rustix::fs::statat(dir, &name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::Directory => {
                let child = open_dir(dir, &name)?;
                clear_dir(&child)?;
                rustix::fs::unlinkat(dir, &name, AtFlags::REMOVEDIR)?;
            }
            Ok(_) => rustix::fs::unlinkat(dir, &name, AtFlags::empty())?,
            Err(Errno::NOENT) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn read_entries(
    file: &mut File,
    format: Format,
    stage: Option<&OwnedFd>,
) -> Result<Vec<Raw>, Failure> {
    file.seek(io::SeekFrom::Start(0))
        .map_err(|error| failed(error.to_string()))?;
    match format {
        Format::Tar => scan(file, stage),
        Format::TarGz => scan(flate2::read::GzDecoder::new(file), stage),
    }
}

/// Counts one staged write. A test can stop the stage after a chosen count.
macro_rules! note_write {
    () => {{
        #[cfg(test)]
        {
            let written = WRITTEN.with(|cell| {
                let next = cell.get() + 1;
                cell.set(next);
                next
            });
            if tripped(written) {
                return Err(failed("the stage was interrupted"));
            }
        }
    }};
}

fn scan(reader: impl Read, stage: Option<&OwnedFd>) -> Result<Vec<Raw>, Failure> {
    #[cfg(test)]
    WRITTEN.with(|cell| cell.set(0));
    let mut archive = tar::Archive::new(reader);
    let mut items = Vec::new();
    let mut links = Vec::new();
    let mut expanded = 0u64;
    let mut seen = 0usize;
    let entries = archive
        .entries()
        .map_err(|error| failed(error.to_string()))?;
    for entry in entries {
        let mut entry = entry.map_err(|error| failed(error.to_string()))?;
        if let Some(item) = one(&mut entry, stage, &mut links, &mut expanded, &mut seen)? {
            items.push(item);
        }
    }
    if let Some(stage) = stage {
        for (path, target) in links {
            write_hardlink(stage, &path, &target)?;
            note_write!();
        }
    }
    Ok(items)
}

fn one(
    entry: &mut tar::Entry<'_, impl Read>,
    stage: Option<&OwnedFd>,
    links: &mut Vec<(PathBuf, PathBuf)>,
    expanded: &mut u64,
    seen: &mut usize,
) -> Result<Option<Raw>, Failure> {
    let kind = classify(entry.header().entry_type())?;
    let size = entry.size();
    account(expanded, size)?;
    if kind == Kind::Meta {
        drain(entry, None, size).map_err(|error| failed(error.to_string()))?;
        return Ok(None);
    }
    *seen += 1;
    if *seen > MAX_ENTRIES {
        return Err(refused("the archive has too many entries"));
    }
    let Some(prepared) = prepare(entry, kind, size)? else {
        return Ok(None);
    };
    let body = materialize(stage, &prepared, entry, size, links)?;
    Ok(Some(Raw {
        path: prepared.path,
        body,
    }))
}

struct Prepared {
    path: PathBuf,
    kind: Kind,
    mode: u32,
    link: Option<PathBuf>,
}

fn prepare(
    entry: &tar::Entry<'_, impl Read>,
    kind: Kind,
    size: u64,
) -> Result<Option<Prepared>, Failure> {
    let mode = entry
        .header()
        .mode()
        .map_err(|error| failed(error.to_string()))?
        & MODE_BITS;
    let raw_path = entry
        .path()
        .map_err(|error| failed(error.to_string()))?
        .into_owned();
    let link = entry
        .link_name()
        .map_err(|error| failed(error.to_string()))?
        .map(std::borrow::Cow::into_owned);
    let Some(path) = relative(&raw_path)? else {
        if kind == Kind::Dir && size == 0 {
            return Ok(None);
        }
        return Err(refused("an entry names the destination itself"));
    };
    if kind != Kind::File && size != 0 {
        return Err(refused(format!(
            "{} carries a body and is not a file",
            path.display()
        )));
    }
    Ok(Some(Prepared {
        path,
        kind,
        mode,
        link,
    }))
}

fn materialize(
    stage: Option<&OwnedFd>,
    prepared: &Prepared,
    entry: &mut tar::Entry<'_, impl Read>,
    size: u64,
    links: &mut Vec<(PathBuf, PathBuf)>,
) -> Result<Body, Failure> {
    let path = &prepared.path;
    match prepared.kind {
        Kind::File => {
            let sha256 = match stage {
                Some(stage) => write_file(stage, path, entry, size, prepared.mode)?,
                None => drain(entry, None, size).map_err(|error| failed(error.to_string()))?,
            };
            if stage.is_some() {
                note_write!();
            }
            Ok(Body::File {
                mode: prepared.mode,
                size,
                sha256,
            })
        }
        Kind::Dir => {
            if let Some(stage) = stage {
                write_dir(stage, path, prepared.mode)?;
                note_write!();
            }
            Ok(Body::Dir {
                mode: prepared.mode,
            })
        }
        Kind::Symlink => {
            let target = prepared
                .link
                .clone()
                .ok_or_else(|| refused(format!("{} is a link without a target", path.display())))?;
            if target.as_os_str().is_empty() {
                return Err(refused(format!(
                    "{} is a link with an empty target",
                    path.display()
                )));
            }
            if let Some(stage) = stage {
                write_symlink(stage, path, &target)?;
                note_write!();
            }
            Ok(Body::Symlink { target })
        }
        Kind::Hard => {
            let target = prepared.link.clone().ok_or_else(|| {
                refused(format!(
                    "{} is a hard link without a target",
                    path.display()
                ))
            })?;
            let Some(target) = relative(&target)? else {
                return Err(refused(format!(
                    "{} is a hard link to the destination",
                    path.display()
                )));
            };
            if stage.is_some() {
                links.push((path.clone(), target.clone()));
            }
            Ok(Body::Hardlink { target })
        }
        Kind::Meta => Err(failed("a metadata entry was read as a file")),
    }
}

fn classify(kind: tar::EntryType) -> Result<Kind, Failure> {
    if kind.is_gnu_sparse() {
        return Err(refused("a sparse entry is refused"));
    }
    if kind.is_pax_global_extensions()
        || kind.is_pax_local_extensions()
        || kind.is_gnu_longname()
        || kind.is_gnu_longlink()
    {
        return Ok(Kind::Meta);
    }
    if kind.is_hard_link() {
        return Ok(Kind::Hard);
    }
    if kind.is_symlink() {
        return Ok(Kind::Symlink);
    }
    if kind.is_dir() {
        return Ok(Kind::Dir);
    }
    if kind.is_file() {
        return Ok(Kind::File);
    }
    Err(refused("an entry is not a file, directory or link"))
}

fn account(total: &mut u64, size: u64) -> Result<(), Failure> {
    *total = total
        .checked_add(size)
        .ok_or_else(|| refused("the archive is larger than 8 GiB"))?;
    if *total > MAX_BYTES {
        return Err(refused("the archive is larger than 8 GiB"));
    }
    Ok(())
}

/// A relative path inside the destination, or `None` for the archive's own root (`.` or empty).
fn relative(path: &Path) -> Result<Option<PathBuf>, Failure> {
    if path.as_os_str().is_empty() {
        return Ok(None);
    }
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => {
                let bytes = part.as_bytes();
                if bytes.is_empty()
                    || bytes.len() > 255
                    || bytes.contains(&b'\n')
                    || bytes.contains(&0)
                {
                    return Err(refused("a path component is not a plain name"));
                }
                clean.push(part);
            }
            Component::CurDir => {}
            Component::ParentDir => return Err(refused("an entry escapes the destination")),
            Component::RootDir | Component::Prefix(_) => {
                return Err(refused("an entry has an absolute path"))
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Ok(None);
    }
    if clean.as_os_str().len() > 4096 {
        return Err(refused("an entry path is too long"));
    }
    Ok(Some(clean))
}

/// Resolves every symlink through the manifest. A chain that leaves the root, or that follows more
/// than [`MAX_LINKS`] links, is refused. The check runs before any stage exists.
fn validate_links(map: &BTreeMap<PathBuf, Node>) -> Result<(), Failure> {
    for (path, node) in map {
        if matches!(node, Node::Symlink { .. }) {
            let mut stack = Vec::new();
            let mut hops = 0usize;
            follow(map, path, &mut stack, &mut hops, path)?;
        }
    }
    Ok(())
}

fn follow(
    map: &BTreeMap<PathBuf, Node>,
    path: &Path,
    stack: &mut Vec<OsString>,
    hops: &mut usize,
    entry: &Path,
) -> Result<(), Failure> {
    for component in path.components() {
        match component {
            Component::Normal(name) => {
                plain_name(name, entry)?;
                stack.push(name.to_os_string());
                let current = joined(stack);
                if let Some(Node::Symlink { target }) = map.get(&current) {
                    *hops += 1;
                    if *hops > MAX_LINKS {
                        return Err(refused(format!(
                            "{} has a symlink chain longer than {MAX_LINKS}",
                            entry.display()
                        )));
                    }
                    stack.pop();
                    follow(map, target, stack, hops, entry)?;
                }
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if stack.pop().is_none() {
                    return Err(refused(format!(
                        "{} points outside the destination",
                        entry.display()
                    )));
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(refused(format!(
                    "{} has an absolute link target",
                    entry.display()
                )));
            }
        }
    }
    Ok(())
}

fn joined(stack: &[OsString]) -> PathBuf {
    let mut path = PathBuf::new();
    for name in stack {
        path.push(name);
    }
    path
}

fn plain_name(name: &OsStr, entry: &Path) -> Result<(), Failure> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 255 || bytes.contains(&b'\n') || bytes.contains(&0) {
        return Err(refused(format!(
            "{} has a link target that is not a plain name",
            entry.display()
        )));
    }
    Ok(())
}

fn drain(
    reader: &mut impl Read,
    mut writer: Option<&mut dyn Write>,
    size: u64,
) -> io::Result<String> {
    let mut hasher = Sha256::new();
    let mut left = size;
    let mut buf = [0u8; CHUNK];
    let cap = u64::try_from(CHUNK).map_err(io::Error::other)?;
    while left > 0 {
        let want = usize::try_from(left.min(cap)).map_err(io::Error::other)?;
        reader.read_exact(&mut buf[..want])?;
        hasher.update(&buf[..want]);
        if let Some(out) = writer.as_mut() {
            out.write_all(&buf[..want])?;
        }
        left -= u64::try_from(want).map_err(io::Error::other)?;
    }
    Ok(hex(&hasher.finalize()))
}

fn write_file(
    stage: &OwnedFd,
    rel: &Path,
    reader: &mut impl Read,
    size: u64,
    mode: u32,
) -> Result<String, Failure> {
    let parent = parent_dir(stage, rel)?;
    let name = leaf(rel)?;
    let fd = rustix::fs::openat(
        &parent,
        name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )
    .map_err(|error| failed(format!("{}: {error}", rel.display())))?;
    let mut file = File::from(fd);
    let digest = drain(reader, Some(&mut file), size)
        .map_err(|error| failed(format!("{}: {error}", rel.display())))?;
    rustix::fs::fchmod(&file, Mode::from_raw_mode(mode))
        .map_err(|error| failed(format!("{}: {error}", rel.display())))?;
    file.sync_all()
        .map_err(|error| failed(format!("{}: {error}", rel.display())))?;
    Ok(digest)
}

fn write_dir(stage: &OwnedFd, rel: &Path, mode: u32) -> Result<(), Failure> {
    let dir = ensure_dir(stage, rel)?;
    rustix::fs::fchmod(&dir, Mode::from_raw_mode(mode))
        .map_err(|error| failed(format!("{}: {error}", rel.display())))
}

fn write_symlink(stage: &OwnedFd, rel: &Path, target: &Path) -> Result<(), Failure> {
    let parent = parent_dir(stage, rel)?;
    rustix::fs::symlinkat(target, &parent, leaf(rel)?)
        .map_err(|error| failed(format!("{}: {error}", rel.display())))
}

fn write_hardlink(stage: &OwnedFd, rel: &Path, target: &Path) -> Result<(), Failure> {
    let parent = parent_dir(stage, rel)?;
    rustix::fs::linkat(stage, target, &parent, leaf(rel)?, AtFlags::empty())
        .map_err(|error| failed(format!("{}: {error}", rel.display())))
}

fn parent_dir(stage: &OwnedFd, rel: &Path) -> Result<OwnedFd, Failure> {
    match rel.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => ensure_dir(stage, parent),
        _ => stage.try_clone().map_err(|error| failed(error.to_string())),
    }
}

fn leaf(rel: &Path) -> Result<&OsStr, Failure> {
    rel.file_name()
        .ok_or_else(|| failed(format!("{} has no name", rel.display())))
}

/// The directory `rel` under `stage`, created as mode `0755` when it is missing.
fn ensure_dir(stage: &OwnedFd, rel: &Path) -> Result<OwnedFd, Failure> {
    let mut at = stage
        .try_clone()
        .map_err(|error| failed(error.to_string()))?;
    if rel.as_os_str().is_empty() {
        return Ok(at);
    }
    for component in rel.components() {
        let Component::Normal(name) = component else {
            return Err(refused(format!("{} is not a directory", rel.display())));
        };
        match open_dir(&at, name) {
            Ok(next) => at = next,
            Err(Errno::NOENT) => {
                rustix::fs::mkdirat(&at, name, Mode::from_raw_mode(DIR_MODE))
                    .map_err(|error| failed(error.to_string()))?;
                let next = open_dir(&at, name).map_err(|error| failed(error.to_string()))?;
                rustix::fs::fchmod(&next, Mode::from_raw_mode(DIR_MODE))
                    .map_err(|error| failed(error.to_string()))?;
                at = next;
            }
            Err(Errno::NOTDIR | Errno::LOOP) => {
                return Err(refused(format!("{} is not a directory", rel.display())));
            }
            Err(error) => return Err(failed(error.to_string())),
        }
    }
    Ok(at)
}

fn finish(items: Vec<Raw>) -> Result<BTreeMap<PathBuf, Node>, Failure> {
    let mut map = BTreeMap::new();
    let mut links = Vec::new();
    for item in items {
        match item.body {
            Body::File { mode, size, sha256 } => {
                place(&mut map, item.path, Node::File { mode, size, sha256 })?;
            }
            Body::Dir { mode } => place(&mut map, item.path, Node::Dir { mode })?,
            Body::Symlink { target } => place(&mut map, item.path, Node::Symlink { target })?,
            Body::Hardlink { target } => links.push((item.path, target)),
        }
    }
    for (path, target) in links {
        let Some(Node::File { mode, size, sha256 }) = map.get(&target) else {
            return Err(refused(format!(
                "{} is a hard link to a non-file",
                path.display()
            )));
        };
        if path == target {
            return Err(refused(format!(
                "{} is a hard link to itself",
                path.display()
            )));
        }
        let node = Node::File {
            mode: *mode,
            size: *size,
            sha256: sha256.clone(),
        };
        place(&mut map, path, node)?;
    }
    let paths: Vec<PathBuf> = map.keys().cloned().collect();
    for path in paths {
        let mut parent = path.parent();
        while let Some(dir) = parent {
            if dir.as_os_str().is_empty() {
                break;
            }
            map.entry(dir.to_path_buf())
                .or_insert(Node::Dir { mode: DIR_MODE });
            parent = dir.parent();
        }
    }
    // One containment rule, after every entry is known: each parent must be a directory.
    // Scanning earlier paths for each file is quadratic even for a flat directory.
    for path in map.keys() {
        let mut parent = path.parent();
        while let Some(dir) = parent {
            if dir.as_os_str().is_empty() {
                break;
            }
            match map.get(dir) {
                Some(Node::Dir { .. }) => {}
                _ => {
                    return Err(refused(format!(
                        "{} is inside a file or a link",
                        path.display()
                    )))
                }
            }
            parent = dir.parent();
        }
    }
    Ok(map)
}

fn place(map: &mut BTreeMap<PathBuf, Node>, path: PathBuf, node: Node) -> Result<(), Failure> {
    if map.contains_key(&path) {
        return Err(refused(format!("{} is named twice", path.display())));
    }
    map.insert(path, node);
    Ok(())
}

/// The owner of every file, directory and symlink this primitive installs.
fn installed_owner() -> (u32, u32) {
    (
        rustix::process::geteuid().as_raw(),
        rustix::process::getegid().as_raw(),
    )
}

/// Whether `root` holds `want`, including the root directory. The walk stops at the first
/// difference and does not read a file once its name, type, owner, mode or length already differs.
fn default_ids() -> Ids {
    let (uid, gid) = installed_owner();
    Ids {
        uid,
        gid,
        mode: DIR_MODE,
    }
}

fn agrees_as(root: &OwnedFd, want: &BTreeMap<PathBuf, Node>, owner: Ids) -> Result<bool, Failure> {
    let stat = rustix::fs::fstat(root).map_err(|error| failed(error.to_string()))?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory
        || (stat.st_uid, stat.st_gid) != (owner.uid, owner.gid)
        || stat.st_mode & COMPARE_MODE != owner.mode
    {
        return Ok(false);
    }
    let kids = child_index(want);
    walk_agree(root, Path::new(""), want, &kids, (owner.uid, owner.gid))
}

fn child_index(nodes: &BTreeMap<PathBuf, Node>) -> BTreeMap<PathBuf, BTreeSet<OsString>> {
    let mut kids: BTreeMap<PathBuf, BTreeSet<OsString>> = BTreeMap::new();
    for path in nodes.keys() {
        let Some(name) = path.file_name() else {
            continue;
        };
        let parent = path.parent().unwrap_or(Path::new(""));
        kids.entry(parent.to_path_buf())
            .or_default()
            .insert(name.to_os_string());
    }
    kids
}

fn walk_agree(
    dir: &OwnedFd,
    prefix: &Path,
    want: &BTreeMap<PathBuf, Node>,
    kids: &BTreeMap<PathBuf, BTreeSet<OsString>>,
    owner: (u32, u32),
) -> Result<bool, Failure> {
    let mut seen = BTreeSet::new();
    let names = list_names(dir).map_err(|error| failed(format!("{}: {error}", label(prefix))))?;
    for name in names {
        let expected = kids.get(prefix);
        if !expected.is_some_and(|names| names.contains(&name)) {
            return Ok(false);
        }
        let rel = child_path(prefix, &name);
        if !entry_agrees(dir, &name, &rel, want, kids, owner)? {
            return Ok(false);
        }
        seen.insert(name);
    }
    let expected_len = kids.get(prefix).map_or(0, BTreeSet::len);
    Ok(seen.len() == expected_len)
}

fn label(prefix: &Path) -> String {
    if prefix.as_os_str().is_empty() {
        ".".to_owned()
    } else {
        prefix.display().to_string()
    }
}

fn child_path(prefix: &Path, name: &OsStr) -> PathBuf {
    if prefix.as_os_str().is_empty() {
        PathBuf::from(name)
    } else {
        prefix.join(name)
    }
}

fn entry_agrees(
    dir: &OwnedFd,
    name: &OsStr,
    rel: &Path,
    want: &BTreeMap<PathBuf, Node>,
    kids: &BTreeMap<PathBuf, BTreeSet<OsString>>,
    owner: (u32, u32),
) -> Result<bool, Failure> {
    let stat = rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|error| failed(format!("{}: {error}", rel.display())))?;
    let Some(node) = want.get(rel) else {
        return Ok(false);
    };
    let same_owner = (stat.st_uid, stat.st_gid) == owner;
    let bits = stat.st_mode & COMPARE_MODE;
    let kind = FileType::from_raw_mode(stat.st_mode);
    match node {
        Node::Dir { mode } => {
            if kind != FileType::Directory || !same_owner || bits != *mode {
                return Ok(false);
            }
            let child = open_dir(dir, name)
                .map_err(|error| failed(format!("{}: {error}", rel.display())))?;
            walk_agree(&child, rel, want, kids, owner)
        }
        Node::File { mode, size, sha256 } => {
            if kind != FileType::RegularFile
                || !same_owner
                || bits != *mode
                || u64::try_from(stat.st_size).ok() != Some(*size)
            {
                return Ok(false);
            }
            match file_digest_at(dir, name, rel, *size)? {
                Some(digest) => Ok(digest == *sha256),
                None => Ok(false),
            }
        }
        Node::Symlink { target } => {
            if kind != FileType::Symlink || !same_owner {
                return Ok(false);
            }
            let got = rustix::fs::readlinkat(dir, name, Vec::new())
                .map_err(|error| failed(format!("{}: {error}", rel.display())))?;
            Ok(Path::new(OsStr::from_bytes(got.to_bytes())) == target)
        }
    }
}

fn file_digest_at(
    dir: &OwnedFd,
    name: &OsStr,
    rel: &Path,
    size: u64,
) -> Result<Option<String>, Failure> {
    let fd = rustix::fs::openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| failed(format!("{}: {error}", rel.display())))?;
    let mut file = File::from(fd);
    let meta = file
        .metadata()
        .map_err(|error| failed(format!("{}: {error}", rel.display())))?;
    if !meta.is_file() || meta.len() != size {
        return Ok(None);
    }
    match hash_bounded(&mut file, size) {
        Ok(digest) => Ok(Some(digest)),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(None),
        Err(error) => Err(failed(format!("{}: {error}", rel.display()))),
    }
}

/// The digest of the opened file when it is still a regular file of `size` bytes. A different
/// length returns `None` before any byte is read. The read itself stops at `size`.
#[cfg(test)]
fn file_digest(path: &Path, size: u64) -> Result<Option<String>, Failure> {
    let mut file = File::options()
        .read(true)
        .custom_flags(NOFOLLOW)
        .open(path)
        .map_err(|error| failed(format!("{}: {error}", path.display())))?;
    let meta = file
        .metadata()
        .map_err(|error| failed(format!("{}: {error}", path.display())))?;
    if !meta.is_file() || meta.len() != size {
        return Ok(None);
    }
    match hash_bounded(&mut file, size) {
        Ok(digest) => Ok(Some(digest)),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(None),
        Err(error) => Err(failed(format!("{}: {error}", path.display()))),
    }
}

fn hash_file(file: &mut File) -> io::Result<String> {
    let size = file.metadata()?.len();
    hash_bounded(file, size)
}

fn hash_bounded(file: &mut File, size: u64) -> io::Result<String> {
    file.seek(io::SeekFrom::Start(0))?;
    let digest = drain(file, None, size)?;
    #[cfg(test)]
    note_hashed(size);
    Ok(digest)
}

fn sync_tree(dir: &OwnedFd) -> Result<(), Failure> {
    for name in list_names(dir).map_err(|error| failed(error.to_string()))? {
        let stat = rustix::fs::statat(dir, &name, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|error| failed(error.to_string()))?;
        if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
            let child = open_dir(dir, &name).map_err(|error| failed(error.to_string()))?;
            sync_tree(&child)?;
        }
    }
    rustix::fs::fsync(dir).map_err(|error| failed(error.to_string()))
}

fn failed(detail: impl Into<String>) -> Failure {
    Failure::new("archive.unpack_failed", detail)
}

fn refused(detail: impl Into<String>) -> Failure {
    Failure::new("archive.entry_refused", detail)
}

#[cfg(test)]
use std::cell::{Cell, RefCell};

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    Stage(usize),
    BeforeCommit,
    Cleanup,
}

#[cfg(test)]
thread_local! {
    static FAULT: Cell<Option<Fault>> = const { Cell::new(None) };
    static WRITTEN: Cell<usize> = const { Cell::new(0) };
    static REVERSE: Cell<bool> = const { Cell::new(false) };
    static EXCHANGES: Cell<usize> = const { Cell::new(0) };
    static HASHED: Cell<u64> = const { Cell::new(0) };
    static SWAP: RefCell<Option<(PathBuf, Vec<u8>)>> = const { RefCell::new(None) };
    static SWAP_ANCESTOR: RefCell<Option<(PathBuf, PathBuf, PathBuf)>> = const { RefCell::new(None) };
    static SWAP_ACQUIRE: RefCell<Option<(PathBuf, PathBuf, PathBuf)>> = const { RefCell::new(None) };
    static MOVE_PARENT: RefCell<Option<(PathBuf, PathBuf)>> = const { RefCell::new(None) };
    static MOVE_ANCESTOR: RefCell<Option<AncestorShift>> = const { RefCell::new(None) };
    static ENTRY_BUDGET: Cell<usize> = const { Cell::new(MAX_ENTRIES) };
    static NAMES_READ: Cell<usize> = const { Cell::new(0) };
    static DRIFT: RefCell<Option<(PathBuf, Vec<u8>)>> = const { RefCell::new(None) };
    static REPLACE: RefCell<Option<(PathBuf, Vec<u8>)>> = const { RefCell::new(None) };
}

/// Lowers the pack entry budget for one test. Dropping it restores the real cap.
#[cfg(test)]
pub(crate) struct EntryBudget;

#[cfg(test)]
impl EntryBudget {
    /// Count at most `limit` names, including names still waiting in outer directories.
    pub(crate) fn limit(limit: usize) -> Self {
        ENTRY_BUDGET.with(|cell| cell.set(limit));
        NAMES_READ.with(|cell| cell.set(0));
        Self
    }
}

#[cfg(test)]
impl Drop for EntryBudget {
    fn drop(&mut self) {
        ENTRY_BUDGET.with(|cell| cell.set(MAX_ENTRIES));
        NAMES_READ.with(|cell| cell.set(0));
    }
}

#[cfg(test)]
pub(crate) fn names_read() -> usize {
    NAMES_READ.with(Cell::get)
}

#[cfg(test)]
fn block_reverse_exchange() -> bool {
    if !REVERSE.with(Cell::get) {
        return false;
    }
    EXCHANGES.with(|cell| {
        let seen = cell.get();
        cell.set(seen.saturating_add(1));
        seen > 0
    })
}

#[cfg(test)]
fn note_hashed(bytes: u64) {
    HASHED.with(|cell| cell.set(cell.get().saturating_add(bytes)));
}

#[cfg(test)]
fn reset_hashed() {
    HASHED.with(|cell| cell.set(0));
}

#[cfg(test)]
fn hashed_bytes() -> u64 {
    HASHED.with(Cell::get)
}

#[cfg(test)]
fn fault_is(fault: Fault) -> bool {
    FAULT.with(|cell| cell.get() == Some(fault))
}

#[cfg(test)]
fn tripped(written: usize) -> bool {
    FAULT.with(|cell| matches!(cell.get(), Some(Fault::Stage(after)) if after == written))
}

/// After the source directory is open and before the archive parent is open, replace `from`.
#[cfg(test)]
fn note_acquiring() -> Result<(), Failure> {
    let Some((from, parked, decoy)) = SWAP_ACQUIRE.with(|slot| slot.borrow_mut().take()) else {
        return Ok(());
    };
    fs::rename(&from, &parked).map_err(|error| pack_failed(error.to_string()))?;
    fs::rename(&decoy, &from).map_err(|error| pack_failed(error.to_string()))?;
    Ok(())
}

/// After the first bytes of a file are read, rewrite that file in place.
#[cfg(test)]
fn note_during_read() -> io::Result<()> {
    let Some((path, bytes)) = DRIFT.with(|slot| slot.borrow_mut().take()) else {
        return Ok(());
    };
    let mut file = fs::OpenOptions::new().write(true).open(path)?;
    file.write_all(&bytes)?;
    file.set_modified(UNIX_EPOCH)?;
    Ok(())
}

/// After the scratch archive is filled, replace one source name with new bytes.
#[cfg(test)]
fn note_packed() -> Result<(), Failure> {
    let Some((path, bytes)) = REPLACE.with(|slot| slot.borrow_mut().take()) else {
        return Ok(());
    };
    fs::remove_file(&path).map_err(|error| pack_failed(error.to_string()))?;
    fs::write(&path, bytes).map_err(|error| pack_failed(error.to_string()))?;
    Ok(())
}

/// After the checked directories are open, move an ancestor so a path lookup would leave them.
#[cfg(test)]
fn note_checked() -> Result<(), Failure> {
    let Some((from, parked, decoy)) = SWAP_ANCESTOR.with(|slot| slot.borrow_mut().take()) else {
        return Ok(());
    };
    fs::rename(&from, &parked).map_err(|error| pack_failed(error.to_string()))?;
    std::os::unix::fs::symlink(&decoy, &from).map_err(|error| pack_failed(error.to_string()))?;
    Ok(())
}

/// Replaces the caller's archive after the snapshot is sealed, so a test can show that later reads
/// do not use that path.
#[cfg(test)]
fn note_snapshot() -> Result<(), Failure> {
    let replacement = SWAP.with(|slot| slot.borrow().clone());
    if let Some((path, bytes)) = replacement {
        fs::write(path, bytes).map_err(|error| failed(error.to_string()))?;
    }
    Ok(())
}

/// Builds a flat file manifest. The containment check has to stay linear in the file count.
#[cfg(test)]
fn finish_files(count: usize) -> Result<(), Failure> {
    let digest = "ab".repeat(32);
    let mut items = Vec::with_capacity(count);
    for index in 0..count {
        items.push(Raw {
            path: PathBuf::from(format!("f{index:06}")),
            body: Body::File {
                mode: 0o644,
                size: 1,
                sha256: digest.clone(),
            },
        });
    }
    finish(items).map(|_| ())
}

/// Stops `archive.unpack` at one point. Dropping the guard clears the stop.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct Interrupt;

#[cfg(test)]
impl Interrupt {
    /// Fail once `entries` have been written into the stage, before the destination is renamed.
    pub(crate) fn after(entries: usize) -> Self {
        FAULT.with(|cell| cell.set(Some(Fault::Stage(entries))));
        Self
    }

    /// Fail after the destination name points at the new tree, before read-back and the parent sync.
    pub(crate) fn before_commit() -> Self {
        FAULT.with(|cell| cell.set(Some(Fault::BeforeCommit)));
        Self
    }

    /// Fail the read-back, then fail the exchange that would put the previous tree back.
    pub(crate) fn reverse_exchange() -> Self {
        FAULT.with(|cell| cell.set(Some(Fault::BeforeCommit)));
        REVERSE.with(|cell| cell.set(true));
        EXCHANGES.with(|cell| cell.set(0));
        Self
    }

    /// Fail while removing the previous tree, after read-back and the parent sync.
    pub(crate) fn during_cleanup() -> Self {
        FAULT.with(|cell| cell.set(Some(Fault::Cleanup)));
        Self
    }
}

#[cfg(test)]
impl Drop for Interrupt {
    fn drop(&mut self) {
        FAULT.with(|cell| cell.set(None));
        REVERSE.with(|cell| cell.set(false));
        EXCHANGES.with(|cell| cell.set(0));
    }
}

/// While the pack handles are being acquired, rename `from` to `parked` and move `decoy` to `from`.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct SwapAcquire;

#[cfg(test)]
impl SwapAcquire {
    /// Arm the move. It runs after the source directory is open and before the archive parent is.
    pub(crate) fn during(from: &Path, parked: &Path, decoy: &Path) -> Self {
        SWAP_ACQUIRE.with(|slot| {
            *slot.borrow_mut() = Some((
                from.to_path_buf(),
                parked.to_path_buf(),
                decoy.to_path_buf(),
            ));
        });
        Self
    }
}

#[cfg(test)]
impl Drop for SwapAcquire {
    fn drop(&mut self) {
        SWAP_ACQUIRE.with(|slot| *slot.borrow_mut() = None);
    }
}

/// After the first bytes of a source file are read, overwrite that file with `bytes`.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct RewriteDuringRead;

#[cfg(test)]
impl RewriteDuringRead {
    /// Arm the rewrite. It runs once the opened file has yielded its first bytes.
    pub(crate) fn at(path: &Path, bytes: &[u8]) -> Self {
        DRIFT.with(|slot| *slot.borrow_mut() = Some((path.to_path_buf(), bytes.to_vec())));
        Self
    }
}

#[cfg(test)]
impl Drop for RewriteDuringRead {
    fn drop(&mut self) {
        DRIFT.with(|slot| *slot.borrow_mut() = None);
    }
}

/// After the scratch archive is filled and before it replaces the destination, replace `path`.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct ReplaceBeforePublish;

#[cfg(test)]
impl ReplaceBeforePublish {
    /// Arm the replacement. The new file is a different inode of `bytes`.
    pub(crate) fn at(path: &Path, bytes: &[u8]) -> Self {
        REPLACE.with(|slot| *slot.borrow_mut() = Some((path.to_path_buf(), bytes.to_vec())));
        Self
    }
}

#[cfg(test)]
impl Drop for ReplaceBeforePublish {
    fn drop(&mut self) {
        REPLACE.with(|slot| *slot.borrow_mut() = None);
    }
}

/// After the checked directories are open, rename `from` to `parked` and point `from` at `decoy`.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct SwapAncestor;

#[cfg(test)]
impl SwapAncestor {
    /// Arm the move. It runs once the source directory and the archive parent are open.
    pub(crate) fn after_open(from: &Path, parked: &Path, decoy: &Path) -> Self {
        SWAP_ANCESTOR.with(|slot| {
            *slot.borrow_mut() = Some((
                from.to_path_buf(),
                parked.to_path_buf(),
                decoy.to_path_buf(),
            ));
        });
        Self
    }
}

#[cfg(test)]
impl Drop for SwapAncestor {
    fn drop(&mut self) {
        SWAP_ANCESTOR.with(|slot| *slot.borrow_mut() = None);
    }
}

/// Before the stage is created, rename the destination parent aside and put a new directory at its path.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct MoveParent;

#[cfg(test)]
impl MoveParent {
    /// Arm the replacement of `from` with a new directory before staging and the exchange.
    pub(crate) fn before_publish(from: &Path, to: &Path) -> Self {
        MOVE_PARENT.with(|slot| *slot.borrow_mut() = Some((from.to_path_buf(), to.to_path_buf())));
        Self
    }
}

#[cfg(test)]
impl Drop for MoveParent {
    fn drop(&mut self) {
        MOVE_PARENT.with(|slot| *slot.borrow_mut() = None);
    }
}

/// After the parents are opened, rename an ancestor and leave a decoy at its old path.
#[cfg(test)]
#[derive(Debug)]
struct AncestorShift {
    from: PathBuf,
    to: PathBuf,
    decoy: PathBuf,
    bytes: Vec<u8>,
}

/// Moves an ancestor of an opened directory onto another tree, then recreates the old path.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct MoveAncestor;

#[cfg(test)]
impl MoveAncestor {
    /// Arm the rename of `from` to `to` once the parents are open, and write `bytes` at `decoy`.
    pub(crate) fn after_open(from: &Path, to: &Path, decoy: &Path, bytes: &[u8]) -> Self {
        MOVE_ANCESTOR.with(|slot| {
            *slot.borrow_mut() = Some(AncestorShift {
                from: from.to_path_buf(),
                to: to.to_path_buf(),
                decoy: decoy.to_path_buf(),
                bytes: bytes.to_vec(),
            });
        });
        Self
    }
}

#[cfg(test)]
impl Drop for MoveAncestor {
    fn drop(&mut self) {
        MOVE_ANCESTOR.with(|slot| *slot.borrow_mut() = None);
    }
}

/// Renames the armed ancestor, then writes the decoy file where the pathname walk will look.
#[cfg(test)]
fn shift_ancestor() -> Result<(), Failure> {
    let Some(plan) = MOVE_ANCESTOR.with(|slot| slot.borrow_mut().take()) else {
        return Ok(());
    };
    fs::rename(&plan.from, &plan.to).map_err(|error| failed(error.to_string()))?;
    if let Some(parent) = plan.decoy.parent() {
        fs::create_dir_all(parent).map_err(|error| failed(error.to_string()))?;
    }
    fs::write(&plan.decoy, plan.bytes).map_err(|error| failed(error.to_string()))?;
    Ok(())
}

/// Moves the armed parent aside, then leaves a new directory with a `planted` file at the old path.
#[cfg(test)]
fn relocate_parent() -> Result<(), Failure> {
    let Some((from, to)) = MOVE_PARENT.with(|slot| slot.borrow_mut().take()) else {
        return Ok(());
    };
    fs::rename(&from, &to).map_err(|error| failed(error.to_string()))?;
    fs::create_dir(&from).map_err(|error| failed(error.to_string()))?;
    fs::write(from.join("planted"), b"new").map_err(|error| failed(error.to_string()))?;
    Ok(())
}

/// After the snapshot is sealed, replace the archive path with `bytes`.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct SwapArchive;

#[cfg(test)]
impl SwapArchive {
    /// Arm the replacement of `path` once the snapshot has been hashed and unlinked.
    pub(crate) fn after_snapshot(path: &Path, bytes: &[u8]) -> Self {
        SWAP.with(|slot| *slot.borrow_mut() = Some((path.to_path_buf(), bytes.to_vec())));
        Self
    }
}

#[cfg(test)]
impl Drop for SwapArchive {
    fn drop(&mut self) {
        SWAP.with(|slot| *slot.borrow_mut() = None);
    }
}

#[cfg(test)]
#[path = "archive_tests.rs"]
mod archive_tests;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MemberRead {
    archive: String,
    sha256: String,
    member: String,
}

/// List one exact regular member in a bounded, digest-pinned gzip tar archive.
///
/// # Errors
///
/// Refuses invalid input, digest mismatch, unsupported archive metadata and missing or ambiguous members.
pub fn archive_member_read(
    system: &impl System,
    input: &serde_json::Value,
) -> Result<String, Failure> {
    const COMPRESSED_LIMIT: u64 = 128 << 20;
    const EXPANDED_LIMIT: u64 = 256 << 20;
    let input: MemberRead = parse(input)?;
    if !absolute(&input.archive)
        || !DIGEST.is_match(&input.sha256)
        || input.member.len() > 255
        || input.member.split('/').any(|part| matches!(part, "" | "." | ".."))
    {
        return Err(invalid("archive member read"));
    }
    let failure = || Failure::new("archive.member_unreadable", "archive member could not be verified");
    let (parent, name, _) = open_parent(&system.path(&input.archive)).map_err(|_| failure())?;
    let file = open_archive_at(&parent, &name).map_err(|_| failure())?;
    let mut bytes = Vec::new();
    file.take(COMPRESSED_LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| failure())?;
    if u64::try_from(bytes.len()).map_or(true, |length| length > COMPRESSED_LIMIT) {
        return Err(failure());
    }
    if crate::sha256(&bytes) != input.sha256 {
        return Err(Failure::new("archive.hash_mismatch", "archive digest differs"));
    }

    let mut expanded = flate2::read::MultiGzDecoder::new(bytes.as_slice()).take(EXPANDED_LIMIT + 1);
    let mut archive = tar::Archive::new(&mut expanded);
    let mut found = false;
    let mut long_name = None;
    for (index, entry) in archive
        .entries()
        .map_err(|_| failure())?
        .raw(true)
        .enumerate()
    {
        let mut entry = entry.map_err(|_| failure())?;
        let kind = entry.header().entry_type();
        if index >= 4096 {
            return Err(failure());
        }
        if kind.is_gnu_longname() {
            if long_name.is_some()
                || entry.path_bytes().as_ref() != b"././@LongLink"
                || !(2..=4097).contains(&entry.size())
            {
                return Err(failure());
            }
            let mut path = Vec::new();
            entry.read_to_end(&mut path).map_err(|_| failure())?;
            if path.pop() != Some(0) || path.contains(&0) {
                return Err(failure());
            }
            long_name = Some(path);
            continue;
        }
        if !(kind.is_file() || kind.is_dir() || kind.is_symlink() || kind.is_hard_link()) {
            return Err(failure());
        }
        let path = long_name
            .take()
            .map_or_else(|| entry.path_bytes(), std::borrow::Cow::Owned);
        if path == input.member.as_bytes() {
            if found || !kind.is_file() {
                return Err(failure());
            }
            found = true;
        }
    }

    // Consume the remainder to validate gzip trailers and enforce the total expansion limit.
    io::copy(&mut expanded, &mut io::sink()).map_err(|_| failure())?;
    if !found || long_name.is_some() || expanded.limit() == 0 {
        return Err(failure());
    }
    Ok(serde_json::json!({"member": input.member, "sha256": input.sha256}).to_string())
}
