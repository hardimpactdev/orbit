//! `archive.pack` writes one archive file from one directory. It opens the source directory and the
//! archive parent, proves those handles are disjoint, and holds them for the listing, the scratch
//! file and publication. A directory that changes while the handles are acquired is not packed as
//! the opened tree. `archive.unpack` makes one directory from one local archive. The archive is
//! copied to a private snapshot and hashed as it is copied. The manifest and the extraction read
//! only that snapshot. The previous tree stays until the new tree has been read back and the parent
//! directory is synced.
//!
//! `file.ensure` places archive bytes and, later, a link. Neither primitive downloads, copies to
//! another machine, or switches a current link.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek as _, Write};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::fs::{scratch, NOFOLLOW};
use crate::{absolute, invalid, parse, Failure, System, DIGEST};

/// `ELOOP` from an `O_NOFOLLOW` open.
const LOOP: i32 = 40;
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
}

/// The archive bytes this call will read. The file is private to this call and is unlinked before
/// the digest is checked, so later reads cannot observe a replacement of the caller's path.
struct Snapshot {
    path: PathBuf,
    file: File,
    digest: String,
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

impl Snapshot {
    /// Copies `archive` into a new file beside `dest`, hashing the bytes that are written.
    fn capture(archive: &Path, dest: &Path) -> Result<Self, Failure> {
        let mut source = open_archive(archive)?;
        let (path, file) = scratch(dest, "snapshot", |path| {
            OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .custom_flags(NOFOLLOW)
                .mode(0o600)
                .open(path)
        })
        .map_err(|error| failed(error.to_string()))?;
        let mut snapshot = Self {
            path,
            file,
            digest: String::new(),
        };
        snapshot.digest = copy_hashed(&mut source, &mut snapshot.file)
            .map_err(|error| failed(error.to_string()))?;
        snapshot
            .file
            .sync_all()
            .map_err(|error| failed(error.to_string()))?;
        snapshot
            .file
            .seek(io::SeekFrom::Start(0))
            .map_err(|error| failed(error.to_string()))?;
        fs::remove_file(&snapshot.path).map_err(|error| failed(error.to_string()))?;
        drop(source);
        Ok(snapshot)
    }
}

/// A directory beside the destination. Dropping it armed removes the stage, never the destination.
/// `archive.restore_failed` disarms it so the previous tree at that path is kept.
struct Stage {
    path: PathBuf,
    armed: bool,
}

impl Stage {
    fn create(dest: &Path) -> Result<Self, Failure> {
        let (path, ()) = scratch(dest, "archive", |path| fs::create_dir(path))
            .map_err(|error| failed(error.to_string()))?;
        if let Err(error) = fs::set_permissions(&path, fs::Permissions::from_mode(STAGE_MODE)) {
            let _ = fs::remove_dir(&path);
            return Err(failed(error.to_string()));
        }
        Ok(Self { path, armed: true })
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

/// Unpacks one local archive into `destination` and answers how many changes it made: `1` when the
/// staged tree is renamed into place, `0` when the directory already holds that tree.
///
/// The archive is copied to a private snapshot and hashed as it is copied. Listing and extraction
/// read only that snapshot. An entry that escapes the destination, an absolute path, and a symlink
/// chain that resolves outside are refused, and the previous tree stays.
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
    let input: Input = parse(input)?;
    if !absolute(&input.archive) || !absolute(&input.destination) || !DIGEST.is_match(&input.sha256)
    {
        return Err(invalid("archive"));
    }
    let (archive, dest) = distinct(
        &system.path(&input.archive),
        &system.path(&input.destination),
    )?;
    let mut snapshot = Snapshot::capture(&archive, &dest)?;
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
    let want = manifest(&mut snapshot.file, input.format)?;
    match disposition(&dest, &want)? {
        None => Ok(0),
        Some(place) => install(
            system,
            &dest,
            place,
            &mut snapshot.file,
            input.format,
            &want,
        ),
    }
}

/// The anchored archive and destination, or `host.input_invalid` when one location contains the other
/// or a mount hides whether the two are disjoint.
fn distinct(archive: &Path, dest: &Path) -> Result<(PathBuf, PathBuf), Failure> {
    let archive = anchor(archive)?;
    let dest = anchor(dest)?;
    prove_disjoint(&archive, &dest, &load_mounts()?)?;
    Ok((archive, dest))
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

/// Refuses when the paths nest, when one directory inode contains the other, or when a mount on the
/// walk has no visible source. A bind of a descendant is followed back to that source, so the
/// destination root is not hidden by the path the caller spelled.
fn prove_disjoint(archive: &Path, dest: &Path, mounts: &[Mount]) -> Result<(), Failure> {
    if archive.starts_with(dest) || dest.starts_with(archive) || same_tree(archive, dest, mounts)? {
        return Err(invalid("the archive and the destination overlap"));
    }
    Ok(())
}

fn same_tree(archive: &Path, dest: &Path, mounts: &[Mount]) -> Result<bool, Failure> {
    Ok(holds(archive, dest, mounts)? || holds(dest, archive, mounts)?)
}

fn holds(path: &Path, dir: &Path, mounts: &[Mount]) -> Result<bool, Failure> {
    let Some(id) = directory_id(dir)? else {
        return Ok(false);
    };
    Ok(ancestor_ids(path, mounts)?.contains(&id))
}

fn directory_id(path: &Path) -> Result<Option<(u64, u64)>, Failure> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(Some((meta.dev(), meta.ino()))),
        Ok(_) => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(failed(error.to_string())),
    }
}

/// How far a chain of bind mounts is followed. The next one cannot be proved disjoint.
const MAX_BIND: usize = 40;

/// One row of `/proc/self/mountinfo`: the mount id, the device, the path inside that filesystem,
/// and the mount point.
#[derive(Debug)]
struct Mount {
    id: u64,
    device: String,
    root: PathBuf,
    point: PathBuf,
}

/// A parent walked from the caller's path, or from a bind mount's source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Chain {
    Visible,
    Source,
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

fn ancestor_ids(path: &Path, mounts: &[Mount]) -> Result<Vec<(u64, u64)>, Failure> {
    let mut ids = Vec::new();
    let mut seen = BTreeSet::new();
    collect_ancestors(path, mounts, &mut ids, &mut seen, Chain::Visible, 0)?;
    Ok(ids)
}

fn collect_ancestors(
    path: &Path,
    mounts: &[Mount],
    ids: &mut Vec<(u64, u64)>,
    seen: &mut BTreeSet<PathBuf>,
    chain: Chain,
    depth: usize,
) -> Result<(), Failure> {
    if depth > MAX_BIND {
        return Err(undetermined());
    }
    let mut current = path.parent().map(Path::to_path_buf);
    while let Some(dir) = current {
        if dir.as_os_str().is_empty() || !seen.insert(dir.clone()) {
            break;
        }
        ids.push(directory_inode(&dir, chain)?);
        if let Some(mount) = mount_at(&dir, mounts) {
            if let Some(source) = bind_source(mount, mounts)? {
                collect_ancestors(&source, mounts, ids, seen, Chain::Source, depth + 1)?;
            }
        }
        current = dir.parent().map(Path::to_path_buf);
    }
    Ok(())
}

fn directory_inode(dir: &Path, chain: Chain) -> Result<(u64, u64), Failure> {
    let meta = match fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(_) if chain == Chain::Source => return Err(undetermined()),
        Err(error) => return Err(failed(error.to_string())),
    };
    if !meta.is_dir() {
        return Err(if chain == Chain::Source {
            undetermined()
        } else {
            failed(format!("{} is not a directory", dir.display()))
        });
    }
    Ok((meta.dev(), meta.ino()))
}

fn mount_at<'a>(dir: &Path, mounts: &'a [Mount]) -> Option<&'a Mount> {
    mounts.iter().rev().find(|mount| mount.point == dir)
}

/// The host path of a bind whose filesystem root is a subdirectory, or `None` when the mount is
/// that filesystem's own root. No visible mount of the same device means the source is hidden.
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
        let parent = parent_dir(&current)?;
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
                pending.push(parent_dir(&source_dir)?);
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

fn parent_dir(dir: &OwnedFd) -> Result<OwnedFd, Failure> {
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

fn mount_id(dir: &OwnedFd) -> Result<u64, Failure> {
    let held = rustix::fs::statx(
        dir,
        "",
        AtFlags::EMPTY_PATH | AtFlags::SYMLINK_NOFOLLOW,
        rustix::fs::StatxFlags::MNT_ID,
    )
    .map_err(|_| undetermined())?;
    if held.stx_mask & rustix::fs::StatxFlags::MNT_ID.bits() == 0 {
        return Err(undetermined());
    }
    Ok(held.stx_mnt_id)
}

fn mount_by_id(id: u64, mounts: &[Mount]) -> Result<&Mount, Failure> {
    mounts
        .iter()
        .find(|mount| mount.id == id)
        .ok_or_else(undetermined)
}

/// One archive file packed from `source`. `sha256` is the digest of that file, `entries` how many
/// files, directories and links it carries, and `changes` is 0 when the file already held those bytes.
///
/// The source directory and the archive parent are opened and held. Disjointness is proved on
/// those handles before the scratch file is created. Listing and publication use the handles, so
/// a changed ancestor does not redirect the pack. A directory that changes while the handles are
/// acquired is not packed as the opened tree.
///
/// # Errors
///
/// `host.input_invalid` when the input is outside the admitted shape, the locations overlap, or
/// disjointness cannot be established. `archive.entry_refused` when an entry is not a file,
/// directory or link, or the tree is past the size cap. `archive.pack_failed` when a read, a write
/// or the read-back fails, or a directory changes while the handles are acquired.
pub fn archive_pack(system: &impl System, input: &serde_json::Value) -> Result<Packed, Failure> {
    let input: PackInput = parse(input)?;
    let mode = mode_bits(&input.mode)?;
    if !absolute(&input.source) || !absolute(&input.archive) {
        return Err(invalid("archive"));
    }
    let checked = open_checked(&system.path(&input.source), &system.path(&input.archive))?;
    #[cfg(test)]
    note_checked()?;
    let listed = list_tree(&checked.source)?;
    let entries =
        u32::try_from(listed.len()).map_err(|_| refused("the archive has too many entries"))?;
    let mut scratch = PackScratch::create(&checked.archive, &checked.archive_name)?;
    fill(&mut scratch.file, input.format, &checked.source, &listed)?;
    scratch
        .file
        .sync_all()
        .map_err(|error| pack_failed(error.to_string()))?;
    let digest = hash_file(&mut scratch.file).map_err(|error| pack_failed(error.to_string()))?;
    let changes = place_archive(&checked, &scratch, &digest, mode)?;
    scratch.disarm();
    rustix::fs::fsync(&checked.archive).map_err(|error| pack_failed(error.to_string()))?;
    let mut written = open_published(&checked.archive, &checked.archive_name)?;
    let read_back = hash_file(&mut written).map_err(|error| pack_failed(error.to_string()))?;
    if read_back != digest {
        return Err(pack_failed("the archive read-back differs"));
    }
    Ok(Packed {
        sha256: digest,
        entries,
        changes,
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
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PackInput {
    source: String,
    archive: String,
    format: Format,
    mode: String,
}

/// One path in the source tree, relative to the source directory.
struct Listed {
    rel: PathBuf,
    kind: ListedKind,
    mode: u32,
    dev: u64,
    ino: u64,
    len: u64,
}

enum ListedKind {
    File,
    Dir,
    Symlink(PathBuf),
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

fn list_tree(root: &OwnedFd) -> Result<Vec<Listed>, Failure> {
    let mut listed = Vec::new();
    let mut bytes = 0u64;
    list_dir(root, Path::new(""), &mut listed, &mut bytes)?;
    Ok(listed)
}

fn list_dir(
    dir: &OwnedFd,
    rel: &Path,
    listed: &mut Vec<Listed>,
    bytes: &mut u64,
) -> Result<(), Failure> {
    for name in entry_names(dir, rel)? {
        let child = child_of(rel, &name)?;
        if listed.len() >= MAX_ENTRIES {
            return Err(refused("the archive has too many entries"));
        }
        let stat = rustix::fs::statat(dir, &name, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|error| pack_failed(format!("{}: {error}", child.display())))?;
        let kind = classify_listed(dir, &name, &child, &stat)?;
        if matches!(kind, ListedKind::File) {
            account(bytes, file_len(stat.st_size)?)?;
        }
        let descend = matches!(kind, ListedKind::Dir);
        listed.push(Listed {
            rel: child.clone(),
            kind,
            mode: stat.st_mode & MODE_BITS,
            dev: stat.st_dev,
            ino: stat.st_ino,
            len: file_len(stat.st_size)?,
        });
        if descend {
            let child_dir = rustix::fs::openat(
                dir,
                &name,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|error| pack_failed(format!("{}: {error}", child.display())))?;
            list_dir(&child_dir, &child, listed, bytes)?;
        }
    }
    Ok(())
}

fn entry_names(dir: &OwnedFd, rel: &Path) -> Result<Vec<OsString>, Failure> {
    let mut names = Vec::new();
    let mut entries =
        Dir::read_from(dir).map_err(|error| pack_failed(format!("{}: {error}", rel.display())))?;
    while let Some(entry) = entries.read() {
        let entry = entry.map_err(|error| pack_failed(error.to_string()))?;
        let bytes = entry.file_name().to_bytes();
        if bytes != b"." && bytes != b".." {
            names.push(OsStr::from_bytes(bytes).to_os_string());
        }
    }
    names.sort();
    Ok(names)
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

fn fill(file: &mut File, format: Format, root: &OwnedFd, listed: &[Listed]) -> Result<(), Failure> {
    match format {
        Format::Tar => {
            write_tar(file, root, listed)?;
            Ok(())
        }
        Format::TarGz => {
            let encoder = flate2::GzBuilder::new()
                .mtime(0)
                .write(file, flate2::Compression::default());
            let encoder = write_tar(encoder, root, listed)?;
            encoder
                .finish()
                .map_err(|error| pack_failed(error.to_string()))?;
            Ok(())
        }
    }
}

fn write_tar<W: Write>(writer: W, root: &OwnedFd, listed: &[Listed]) -> Result<W, Failure> {
    let mut builder = tar::Builder::new(writer);
    let mut first: BTreeMap<(u64, u64), PathBuf> = BTreeMap::new();
    for item in listed {
        match &item.kind {
            ListedKind::File => {
                if let Some(target) = first.get(&(item.dev, item.ino)).cloned() {
                    append_link(
                        &mut builder,
                        &item.rel,
                        &target,
                        item.mode,
                        tar::EntryType::Link,
                    )?;
                } else {
                    first.insert((item.dev, item.ino), item.rel.clone());
                    append_file(&mut builder, root, item)?;
                }
            }
            ListedKind::Dir => append_empty(
                &mut builder,
                &item.rel,
                item.mode,
                tar::EntryType::Directory,
            )?,
            ListedKind::Symlink(target) => append_link(
                &mut builder,
                &item.rel,
                target,
                item.mode,
                tar::EntryType::Symlink,
            )?,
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
) -> Result<(), Failure> {
    let mut header = plain_header(item.mode, item.len, tar::EntryType::Regular);
    let mut file = open_listed(root, &item.rel)?;
    let meta = file
        .metadata()
        .map_err(|error| pack_failed(error.to_string()))?;
    if meta.dev() != item.dev || meta.ino() != item.ino || meta.len() != item.len {
        return Err(pack_failed(format!(
            "{} changed while it was packed",
            item.rel.display()
        )));
    }
    let mut limited = (&mut file).take(item.len);
    builder
        .append_data(&mut header, &item.rel, &mut limited)
        .map_err(|error| pack_failed(format!("{}: {error}", item.rel.display())))?;
    if limited.limit() != 0 {
        return Err(pack_failed(format!(
            "{} changed while it was packed",
            item.rel.display()
        )));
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
        if held == digest {
            set_mode_fd(&existing, mode)?;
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
    if held.st_mode & MODE_BITS != mode {
        rustix::fs::fchmod(file, Mode::from_raw_mode(mode))
            .map_err(|error| pack_failed(error.to_string()))?;
    }
    Ok(())
}

fn pack_failed(detail: impl Into<String>) -> Failure {
    Failure::new("archive.pack_failed", detail)
}

fn open_archive(path: &Path) -> Result<File, Failure> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => return Err(failed("the archive is a link")),
        Ok(meta) if !meta.is_file() => return Err(failed("the archive is not a file")),
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(failed("the archive is missing"))
        }
        Err(error) => return Err(failed(error.to_string())),
    }
    File::options()
        .read(true)
        .custom_flags(NOFOLLOW)
        .open(path)
        .map_err(|error| {
            if error.raw_os_error() == Some(LOOP) {
                failed("the archive is a link")
            } else {
                failed(error.to_string())
            }
        })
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
fn disposition(dest: &Path, want: &BTreeMap<PathBuf, Node>) -> Result<Option<Place>, Failure> {
    match fs::symlink_metadata(dest) {
        Ok(meta) if meta.is_dir() => {
            if agrees(dest, want)? {
                Ok(None)
            } else {
                Ok(Some(Place::Exchange))
            }
        }
        Ok(_) => Err(failed("the destination is not a directory")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Some(Place::Create)),
        Err(error) => Err(failed(error.to_string())),
    }
}

fn install(
    system: &impl System,
    dest: &Path,
    place: Place,
    file: &mut File,
    format: Format,
    want: &BTreeMap<PathBuf, Node>,
) -> Result<u32, Failure> {
    let parent = dest
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .ok_or_else(|| failed("the destination has no parent"))?;
    let mut stage = Stage::create(dest)?;
    let written = finish(read_entries(file, format, Some(&stage.path))?)?;
    if written != *want {
        return Err(failed("the snapshot did not yield the same manifest"));
    }
    fs::set_permissions(&stage.path, fs::Permissions::from_mode(DIR_MODE))
        .map_err(|error| failed(error.to_string()))?;
    if !agrees(&stage.path, want)? {
        return Err(failed("the stage does not match the archive"));
    }
    sync_tree(&stage.path)?;
    publish(&stage.path, dest, place)?;
    if let Err(error) = confirm(system, parent, dest, want) {
        return Err(restore_after(
            system, parent, &mut stage, dest, place, error,
        ));
    }
    // Commit point. The destination holds the new tree, the read-back matched, and the parent
    // directory is synced. The previous tree, when there was one, still sits at the stage path.
    // A failure past this point is cleanup of that previous tree, not a failed unpack.
    stage.disarm();
    if place == Place::Exchange {
        remove_previous(system, parent, &stage.path)?;
    }
    Ok(1)
}

fn confirm(
    system: &impl System,
    parent: &Path,
    dest: &Path,
    want: &BTreeMap<PathBuf, Node>,
) -> Result<(), Failure> {
    #[cfg(test)]
    if fault_is(Fault::BeforeCommit) {
        return Err(failed("the read-back was interrupted"));
    }
    if !agrees(dest, want)? {
        return Err(failed("the destination read-back differs"));
    }
    system
        .sync_dir(parent)
        .map_err(|error| failed(error.to_string()))
}

fn restore_after(
    system: &impl System,
    parent: &Path,
    stage: &mut Stage,
    dest: &Path,
    place: Place,
    error: Failure,
) -> Failure {
    match undo(system, parent, &stage.path, dest, place) {
        Ok(()) => error,
        Err(Undo::Kept(detail)) => {
            // The reverse exchange failed. The stage path still holds the previous tree, and
            // dropping an armed stage would delete that recovery copy.
            stage.disarm();
            Failure::new(
                "archive.restore_failed",
                format!(
                    "{}; {detail}; the previous tree remains at {}",
                    error.detail,
                    stage.path.display()
                ),
            )
        }
        Err(Undo::Lost(detail)) => Failure::new(
            "archive.restore_failed",
            format!("{}; {detail}", error.detail),
        ),
    }
}

fn publish(stage: &Path, dest: &Path, place: Place) -> Result<(), Failure> {
    match place {
        Place::Create => {
            fs::rename(stage, dest).map_err(|error| failed(format!("rename: {error}")))
        }
        Place::Exchange => exchange(stage, dest),
    }
}

/// Why putting the previous tree back failed. `Kept` means that tree is still at the stage path.
enum Undo {
    Kept(String),
    Lost(String),
}

fn undo(
    system: &impl System,
    parent: &Path,
    stage: &Path,
    dest: &Path,
    place: Place,
) -> Result<(), Undo> {
    match place {
        Place::Create => {
            fs::remove_dir_all(dest).map_err(|error| Undo::Lost(format!("restore: {error}")))?;
        }
        Place::Exchange => {
            exchange(stage, dest).map_err(|error| Undo::Kept(error.detail))?;
        }
    }
    system
        .sync_dir(parent)
        .map_err(|error| Undo::Lost(format!("restore: {error}")))
}

fn exchange(left: &Path, right: &Path) -> Result<(), Failure> {
    #[cfg(test)]
    if block_reverse_exchange() {
        return Err(failed("exchange: the reverse exchange was interrupted"));
    }
    rustix::fs::renameat_with(
        rustix::fs::CWD,
        left,
        rustix::fs::CWD,
        right,
        rustix::fs::RenameFlags::EXCHANGE,
    )
    .map_err(|error| failed(format!("exchange: {error}")))
}

fn remove_previous(system: &impl System, parent: &Path, path: &Path) -> Result<(), Failure> {
    #[cfg(test)]
    if fault_is(Fault::Cleanup) {
        return Err(Failure::new(
            "archive.cleanup_failed",
            "the previous tree could not be removed: the cleanup was interrupted",
        ));
    }
    fs::remove_dir_all(path).map_err(|error| {
        Failure::new(
            "archive.cleanup_failed",
            format!("the previous tree could not be removed: {error}"),
        )
    })?;
    system.sync_dir(parent).map_err(|error| {
        Failure::new(
            "archive.cleanup_failed",
            format!("the previous tree was removed but the parent could not be synced: {error}"),
        )
    })
}

fn read_entries(
    file: &mut File,
    format: Format,
    stage: Option<&Path>,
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

fn scan(reader: impl Read, stage: Option<&Path>) -> Result<Vec<Raw>, Failure> {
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
    stage: Option<&Path>,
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
    stage: Option<&Path>,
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
    stage: &Path,
    rel: &Path,
    reader: &mut impl Read,
    size: u64,
    mode: u32,
) -> Result<String, Failure> {
    let path = stage.join(rel);
    if let Some(parent) = path.parent() {
        ensure_dir(parent)?;
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(NOFOLLOW)
        .mode(0o600)
        .open(&path)
        .map_err(|error| failed(format!("{}: {error}", rel.display())))?;
    let digest = drain(reader, Some(&mut file), size)
        .map_err(|error| failed(format!("{}: {error}", rel.display())))?;
    file.set_permissions(fs::Permissions::from_mode(mode))
        .map_err(|error| failed(format!("{}: {error}", rel.display())))?;
    file.sync_all()
        .map_err(|error| failed(format!("{}: {error}", rel.display())))?;
    Ok(digest)
}

fn write_dir(stage: &Path, rel: &Path, mode: u32) -> Result<(), Failure> {
    let path = stage.join(rel);
    ensure_dir(&path)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(mode))
        .map_err(|error| failed(format!("{}: {error}", rel.display())))
}

fn write_symlink(stage: &Path, rel: &Path, target: &Path) -> Result<(), Failure> {
    let path = stage.join(rel);
    if let Some(parent) = path.parent() {
        ensure_dir(parent)?;
    }
    std::os::unix::fs::symlink(target, &path)
        .map_err(|error| failed(format!("{}: {error}", rel.display())))
}

fn write_hardlink(stage: &Path, rel: &Path, target: &Path) -> Result<(), Failure> {
    let path = stage.join(rel);
    if let Some(parent) = path.parent() {
        ensure_dir(parent)?;
    }
    fs::hard_link(stage.join(target), &path)
        .map_err(|error| failed(format!("{}: {error}", rel.display())))
}

fn ensure_dir(path: &Path) -> Result<(), Failure> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => Err(refused(format!("{} is not a directory", path.display()))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if let Some(parent) = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
            {
                ensure_dir(parent)?;
            }
            fs::create_dir(path).map_err(|error| failed(error.to_string()))?;
            fs::set_permissions(path, fs::Permissions::from_mode(DIR_MODE))
                .map_err(|error| failed(error.to_string()))
        }
        Err(error) => Err(failed(error.to_string())),
    }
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
fn agrees(root: &Path, want: &BTreeMap<PathBuf, Node>) -> Result<bool, Failure> {
    let owner = installed_owner();
    let meta = fs::symlink_metadata(root).map_err(|error| failed(error.to_string()))?;
    if !meta.is_dir() || (meta.uid(), meta.gid()) != owner || meta.mode() & COMPARE_MODE != DIR_MODE
    {
        return Ok(false);
    }
    let kids = child_index(want);
    walk_agree(root, Path::new(""), want, &kids, owner)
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
    dir: &Path,
    prefix: &Path,
    want: &BTreeMap<PathBuf, Node>,
    kids: &BTreeMap<PathBuf, BTreeSet<OsString>>,
    owner: (u32, u32),
) -> Result<bool, Failure> {
    let mut seen = BTreeSet::new();
    let listed =
        fs::read_dir(dir).map_err(|error| failed(format!("{}: {error}", dir.display())))?;
    for entry in listed {
        let entry = entry.map_err(|error| failed(error.to_string()))?;
        let name = entry.file_name();
        let expected = kids.get(prefix);
        if !expected.is_some_and(|names| names.contains(&name)) {
            return Ok(false);
        }
        seen.insert(name.clone());
        let rel = child_path(prefix, &name);
        if !entry_agrees(&dir.join(&name), &rel, want, kids, owner)? {
            return Ok(false);
        }
    }
    let expected_len = kids.get(prefix).map_or(0, BTreeSet::len);
    Ok(seen.len() == expected_len)
}

fn child_path(prefix: &Path, name: &OsStr) -> PathBuf {
    if prefix.as_os_str().is_empty() {
        PathBuf::from(name)
    } else {
        prefix.join(name)
    }
}

fn entry_agrees(
    path: &Path,
    rel: &Path,
    want: &BTreeMap<PathBuf, Node>,
    kids: &BTreeMap<PathBuf, BTreeSet<OsString>>,
    owner: (u32, u32),
) -> Result<bool, Failure> {
    let meta = fs::symlink_metadata(path)
        .map_err(|error| failed(format!("{}: {error}", rel.display())))?;
    let Some(node) = want.get(rel) else {
        return Ok(false);
    };
    let same_owner = (meta.uid(), meta.gid()) == owner;
    match node {
        Node::Dir { mode } => {
            if !meta.is_dir() || !same_owner || meta.mode() & COMPARE_MODE != *mode {
                return Ok(false);
            }
            walk_agree(path, rel, want, kids, owner)
        }
        Node::File { mode, size, sha256 } => {
            if !meta.is_file()
                || !same_owner
                || meta.mode() & COMPARE_MODE != *mode
                || meta.len() != *size
            {
                return Ok(false);
            }
            match file_digest(path, *size)? {
                Some(digest) => Ok(digest == *sha256),
                None => Ok(false),
            }
        }
        Node::Symlink { target } => {
            if !meta.file_type().is_symlink() || !same_owner {
                return Ok(false);
            }
            let got = fs::read_link(path)
                .map_err(|error| failed(format!("{}: {error}", rel.display())))?;
            Ok(&got == target)
        }
    }
}

/// The digest of the opened file when it is still a regular file of `size` bytes. A different
/// length returns `None` before any byte is read. The read itself stops at `size`.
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

fn sync_tree(dir: &Path) -> Result<(), Failure> {
    let listed = fs::read_dir(dir).map_err(|error| failed(error.to_string()))?;
    for entry in listed {
        let entry = entry.map_err(|error| failed(error.to_string()))?;
        let path = entry.path();
        if fs::symlink_metadata(&path)
            .map_err(|error| failed(error.to_string()))?
            .is_dir()
        {
            sync_tree(&path)?;
        }
    }
    fs::File::open(dir)
        .and_then(|file| file.sync_all())
        .map_err(|error| failed(error.to_string()))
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
