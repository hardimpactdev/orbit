//! `archive.unpack`: one directory made from one local archive. The archive's bytes must hash to the
//! order's digest before anything is written. Entries are staged beside the destination and moved
//! in with one rename, so a failure leaves the previous tree where it was.
//!
//! `file.ensure` places the archive bytes and, later, a link. This primitive does not download and
//! does not switch a current link.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek as _, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;
use sha2::{Digest as _, Sha256};

use crate::fs::{scratch, NOFOLLOW};
use crate::{absolute, invalid, parse, Failure, System, DIGEST};

/// `ELOOP` from an `O_NOFOLLOW` open.
const LOOP: i32 = 40;
/// Permission bits kept from an archive entry. Setuid, setgid and sticky are cleared.
const MODE_BITS: u32 = 0o777;
/// Mode of a directory this primitive creates, including one the archive does not name.
const DIR_MODE: u32 = 0o755;
/// The stage directory is private until the rename.
const STAGE_MODE: u32 = 0o700;
/// How many entries one archive may hold.
const MAX_ENTRIES: usize = 1_000_000;
/// How many entry bytes one archive may expand to: 8 GiB.
const MAX_BYTES: u64 = 8 << 30;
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
    File { mode: u32, sha256: String },
    Dir { mode: u32 },
    Symlink { target: PathBuf },
    Hardlink { target: PathBuf },
}

/// What a path in the destination must hold for the archive to be there already.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Node {
    File {
        mode: u32,
        sha256: String,
    },
    Dir {
        mode: u32,
    },
    Symlink {
        target: PathBuf,
    },
    /// A socket, device or fifo. It never matches an archive entry, so the tree is replaced.
    Other,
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

/// A directory beside the destination. Dropping it armed removes the stage, never the destination.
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
/// The archive is a file on the host. Its bytes must hash to `sha256` before anything is written.
/// `format` is `tar` or `tar.gz`. An entry that escapes the destination, an absolute path, and a
/// link that points outside are refused, and the previous tree stays.
///
/// # Errors
///
/// `host.input_invalid` for an input outside the admitted shape, `archive.digest_mismatch` when the
/// file's hash differs, `archive.entry_refused` for an entry that is not a safe file, directory or
/// link inside the destination, and `archive.unpack_failed` for a failed read, write or read-back.
pub fn archive_unpack(system: &impl System, input: &serde_json::Value) -> Result<u32, Failure> {
    let input: Input = parse(input)?;
    if !absolute(&input.archive) || !absolute(&input.destination) || !DIGEST.is_match(&input.sha256)
    {
        return Err(invalid("archive"));
    }
    if input.archive == input.destination
        || nested(&input.archive, &input.destination)
        || nested(&input.destination, &input.archive)
    {
        return Err(invalid("the archive and the destination overlap"));
    }
    let archive = system.path(&input.archive);
    let dest = system.path(&input.destination);
    let mut file = open_archive(&archive)?;
    let identity = file_identity(&file)?;
    let digest = hash_file(&mut file).map_err(|error| failed(error.to_string()))?;
    if digest != input.sha256 {
        return Err(Failure::new(
            "archive.digest_mismatch",
            format!("the archive hashes to {digest}, not {}", input.sha256),
        ));
    }
    // The hash and the entry scan are separate reads. A file that changes between them is refused
    // before the stage exists, so a bad or swapped archive writes nothing.
    let want = finish(read_entries(&mut file, input.format, None)?)?;
    same_bytes(&mut file, &digest, identity)?;
    let place = match fs::symlink_metadata(&dest) {
        Ok(meta) if meta.is_dir() => {
            if disk(&dest)? == want {
                return Ok(0);
            }
            Place::Exchange
        }
        Ok(_) => return Err(failed("the destination is not a directory")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Place::Create,
        Err(error) => return Err(failed(error.to_string())),
    };
    let parent = dest
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .ok_or_else(|| failed("the destination has no parent"))?;
    match fs::symlink_metadata(parent) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(failed("the parent of the destination is not a directory")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(failed("the parent of the destination is missing"))
        }
        Err(error) => return Err(failed(error.to_string())),
    }
    let mut stage = Stage::create(&dest)?;
    let written = finish(read_entries(&mut file, input.format, Some(&stage.path))?)?;
    if written != want {
        return Err(failed("the archive changed while it was staged"));
    }
    same_bytes(&mut file, &digest, identity)?;
    if disk(&stage.path)? != want {
        return Err(failed("the stage does not match the archive"));
    }
    fs::set_permissions(&stage.path, fs::Permissions::from_mode(DIR_MODE))
        .map_err(|error| failed(error.to_string()))?;
    sync_tree(&stage.path)?;
    commit(&stage.path, &dest, place)?;
    stage.disarm();
    // After an exchange the previous tree sits at the stage path. The destination already holds the
    // new tree, so removing the previous one cannot roll that tree back.
    if fs::symlink_metadata(&stage.path).is_ok() {
        fs::remove_dir_all(&stage.path)
            .map_err(|error| failed(format!("the previous tree could not be removed: {error}")))?;
    }
    system
        .sync_dir(parent)
        .map_err(|error| failed(error.to_string()))?;
    if disk(&dest)? != want {
        return Err(failed("the destination read-back differs"));
    }
    Ok(1)
}

fn nested(path: &str, parent: &str) -> bool {
    path.strip_prefix(parent)
        .is_some_and(|rest| rest.starts_with('/'))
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

fn file_identity(file: &File) -> Result<(u64, u64, u64), Failure> {
    let meta = file.metadata().map_err(|error| failed(error.to_string()))?;
    Ok((meta.dev(), meta.ino(), meta.len()))
}

fn hash_file(file: &mut File) -> io::Result<String> {
    file.seek(io::SeekFrom::Start(0))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; CHUNK];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex(&hasher.finalize()))
}

/// The file still holds the digest that was checked, on the same inode.
fn same_bytes(file: &mut File, digest: &str, identity: (u64, u64, u64)) -> Result<(), Failure> {
    let again = hash_file(file).map_err(|error| failed(error.to_string()))?;
    if again != digest || file_identity(file)? != identity {
        return Err(failed("the archive changed while it was read"));
    }
    Ok(())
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
            link_inside(path, &target)?;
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

/// A symlink target stays inside the destination when it is relative and `..` never climbs out.
fn link_inside(entry: &Path, target: &Path) -> Result<(), Failure> {
    if target.as_os_str().is_empty() {
        return Err(refused(format!(
            "{} is a link with an empty target",
            entry.display()
        )));
    }
    let mut depth = entry.parent().map_or(0, |parent| {
        parent
            .components()
            .filter(|component| matches!(component, Component::Normal(_)))
            .count()
    });
    for component in target.components() {
        match component {
            Component::Normal(part) => {
                let bytes = part.as_bytes();
                if bytes.is_empty()
                    || bytes.len() > 255
                    || bytes.contains(&b'\n')
                    || bytes.contains(&0)
                {
                    return Err(refused(format!(
                        "{} has a link target that is not a plain name",
                        entry.display()
                    )));
                }
                depth += 1;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if depth == 0 {
                    return Err(refused(format!(
                        "{} points outside the destination",
                        entry.display()
                    )));
                }
                depth -= 1;
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(refused(format!(
                    "{} has an absolute link target",
                    entry.display()
                )))
            }
        }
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
            Body::File { mode, sha256 } => place(&mut map, item.path, Node::File { mode, sha256 })?,
            Body::Dir { mode } => place(&mut map, item.path, Node::Dir { mode })?,
            Body::Symlink { target } => place(&mut map, item.path, Node::Symlink { target })?,
            Body::Hardlink { target } => links.push((item.path, target)),
        }
    }
    for (path, target) in links {
        let Some(Node::File { mode, sha256 }) = map.get(&target) else {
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
    let mut parent = path.parent();
    while let Some(dir) = parent {
        if dir.as_os_str().is_empty() {
            break;
        }
        if let Some(existing) = map.get(dir) {
            if !matches!(existing, Node::Dir { .. }) {
                return Err(refused(format!(
                    "{} is inside a file or a link",
                    path.display()
                )));
            }
        }
        parent = dir.parent();
    }
    if !matches!(node, Node::Dir { .. })
        && map
            .keys()
            .any(|other| other.starts_with(&path) && other != &path)
    {
        return Err(refused(format!(
            "{} has children and is not a directory",
            path.display()
        )));
    }
    map.insert(path, node);
    Ok(())
}

fn disk(root: &Path) -> Result<BTreeMap<PathBuf, Node>, Failure> {
    let mut map = BTreeMap::new();
    walk(root, Path::new(""), &mut map)?;
    Ok(map)
}

fn walk(dir: &Path, prefix: &Path, map: &mut BTreeMap<PathBuf, Node>) -> Result<(), Failure> {
    let listed =
        fs::read_dir(dir).map_err(|error| failed(format!("{}: {error}", dir.display())))?;
    for entry in listed {
        let entry = entry.map_err(|error| failed(error.to_string()))?;
        let name = entry.file_name();
        let rel = if prefix.as_os_str().is_empty() {
            PathBuf::from(&name)
        } else {
            prefix.join(&name)
        };
        let path = dir.join(&name);
        let meta = fs::symlink_metadata(&path)
            .map_err(|error| failed(format!("{}: {error}", rel.display())))?;
        let mode = meta.mode() & MODE_BITS;
        let node = if meta.file_type().is_symlink() {
            let target = fs::read_link(&path)
                .map_err(|error| failed(format!("{}: {error}", rel.display())))?;
            Node::Symlink { target }
        } else if meta.is_dir() {
            walk(&path, &rel, map)?;
            Node::Dir { mode }
        } else if meta.is_file() {
            let sha256 = hash_path(&path)?;
            Node::File { mode, sha256 }
        } else {
            Node::Other
        };
        map.insert(rel, node);
    }
    Ok(())
}

fn hash_path(path: &Path) -> Result<String, Failure> {
    let mut file = File::options()
        .read(true)
        .custom_flags(NOFOLLOW)
        .open(path)
        .map_err(|error| failed(format!("{}: {error}", path.display())))?;
    hash_file(&mut file).map_err(|error| failed(format!("{}: {error}", path.display())))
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

fn commit(stage: &Path, dest: &Path, place: Place) -> Result<(), Failure> {
    match place {
        Place::Create => {
            fs::rename(stage, dest).map_err(|error| failed(format!("rename: {error}")))
        }
        Place::Exchange => rustix::fs::renameat_with(
            rustix::fs::CWD,
            stage,
            rustix::fs::CWD,
            dest,
            rustix::fs::RenameFlags::EXCHANGE,
        )
        .map_err(|error| failed(format!("exchange: {error}"))),
    }
}

fn failed(detail: impl Into<String>) -> Failure {
    Failure::new("archive.unpack_failed", detail)
}

fn refused(detail: impl Into<String>) -> Failure {
    Failure::new("archive.entry_refused", detail)
}

#[cfg(test)]
thread_local! {
    static FAIL_AFTER: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    static WRITTEN: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Stops a staging write after some entries, as a crash during the stage. The destination is not renamed.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct Interrupt;

#[cfg(test)]
impl Interrupt {
    /// Fail once `entries` have been written into the stage.
    pub(crate) fn after(entries: usize) -> Self {
        FAIL_AFTER.with(|cell| cell.set(Some(entries)));
        Self
    }
}

#[cfg(test)]
impl Drop for Interrupt {
    fn drop(&mut self) {
        FAIL_AFTER.with(|cell| cell.set(None));
    }
}

#[cfg(test)]
fn tripped(written: usize) -> bool {
    FAIL_AFTER.with(|cell| cell.get() == Some(written))
}

#[cfg(test)]
#[path = "archive_tests.rs"]
mod archive_tests;
