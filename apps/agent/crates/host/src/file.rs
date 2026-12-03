//! `file.ensure`: one file, folder or link, with its owner and mode, or its absence. Lifted from `Site::file`, `Site::link`
//! and `replace` of the route family. A file's content is a blob, or the bytes of another plain file on the same host.
//!
//! With `at`, the path is inside one Incus instance on the Node, reached through `incus file` alone ([`crate::at`]): a file
//! with a numeric owner and content from a blob or a plain file on the Node (`node_file`), a folder, or the absence of either.

use std::fs as stdfs;
use std::io::Read as _;
use std::os::unix::fs::{fchown, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::Path;

use serde::Deserialize;

use crate::at::{objects, At, Held, Ids, Kind};
use crate::conditional;
use crate::fs;
use crate::{absolute, invalid, parse, sha256, BlobRef, Failure, Owner, System, DIGEST};

/// `O_DIRECTORY`: the open fails unless the path is a folder.
const DIRECTORY: i32 = 0o200_000;
/// `O_NONBLOCK`: a pipe swapped in for a source never holds the open.
const NONBLOCK: i32 = 0o4000;
/// `ELOOP`: an `O_NOFOLLOW` open met a link.
const LOOP: i32 = 40;

#[derive(Debug, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
enum Input {
    /// A plain file with this content: a blob in `content`, or the bytes of the plain file at `source_path`, which must hash
    /// to `source_sha256` when it is set. Exactly one of the two is set. When `from_sha256` is set, a live file must still
    /// hold that digest, or already the content, else nothing changes.
    File {
        path: String,
        content: Option<BlobRef>,
        source_path: Option<String>,
        source_sha256: Option<String>,
        owner: Owner,
        from_sha256: Option<String>,
        #[serde(default)]
        expect_absent: bool,
    },
    /// Converge one file through the named account, preserving an existing file's group.
    AccountFile { path: String, content: BlobRef, user: String, uid: u32, mode: String },
    /// Change the group and mode of an existing plain file owned by the named user.
    Metadata { path: String, owner: Owner },
    /// A folder, made with its parents when missing.
    Directory { path: String, owner: Owner },
    /// A link to `target`, replaced atomically when it differs; an empty folder in its place is removed, a full one fails.
    Link { path: String, target: String, user: String, group: String },
    /// Nothing at the path. A folder goes with its content only when `recursive` is set.
    Absent {
        path: String,
        #[serde(default)]
        recursive: bool,
        from_revision: Option<FileRevision>,
    },
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileRevision {
    sha256: String,
    uid: u32,
    gid: u32,
    mode: String,
}

/// What an order with `at` asks for inside the instance.
#[derive(Debug, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
enum InInput {
    /// A plain file with this content, owner and mode, written whole when any of them differs. A `node_file` must hash to
    /// `source_sha256` when it is set.
    File {
        at: At,
        path: String,
        content: InContent,
        source_sha256: Option<String>,
        owner: Ids,
        #[serde(default)]
        private: bool,
    },
    /// Atomically publish one staged file under a sibling name as a numeric guest account.
    Move { at: At, path: String, staged: String, sha256: String, uid: u32, gid: u32 },
    /// A link to the exact target.
    Link { at: At, path: String, target: String },
    /// A folder, made with the owner and mode when missing; its parent must be a folder. A folder that is there answers 0
    /// without an owner or mode check.
    Directory { at: At, path: String, owner: Ids },
    /// Nothing at the path. A folder goes with its tree only when `recursive` is set.
    Absent {
        at: At,
        path: String,
        #[serde(default)]
        recursive: bool,
    },
}

/// A file's content inside an instance: a blob, or the bytes of the plain file at an absolute path on the Node.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum InContent {
    Blob(BlobRef),
    Node(NodeFile),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NodeFile {
    node_file: String,
}

/// Converges the path and answers how many changes it made: `0` on a repeat. With `at`, see [`file_in`].
///
/// # Errors
///
/// `host.input_invalid` for an input outside the admitted shape, `host.content_missing` for a blob the executor did not
/// read, `file.source_missing`, `file.source_link`, `file.source_not_file`, `file.source_alias` or `file.source_mismatch`
/// for a source path that is not a plain file of its own with the named digest, `owned_revision_conflict` when a guarded
/// file changed outside the render, and `file.ensure_failed` for any failed change, read or read-back.
pub fn file_ensure(system: &impl System, input: &serde_json::Value) -> Result<u32, Failure> {
    if input.get("at").is_some() {
        return file_in(system, input);
    }
    let input: Input = parse(input)?;
    let failed = |detail: String| Failure::new("file.ensure_failed", detail);
    match input {
        Input::File { path, content, source_path, source_sha256, owner, from_sha256, expect_absent } => {
            if expect_absent {
                let (Some(content), None, None, None) = (content, source_path, source_sha256, from_sha256) else {
                    return Err(invalid("expected-absent file creation requires blob content and no other guard"));
                };
                return conditional::create_file(system, &path, &content, &owner, true);
            }
            let digest = |value: &Option<String>| value.as_ref().is_some_and(|digest| !DIGEST.is_match(digest));
            if !absolute(&path) || !owner.valid() || digest(&from_sha256) || digest(&source_sha256) {
                return Err(invalid("file"));
            }
            let dest = system.path(&path);
            // A source is a file this order must never change: `apart` keeps the destination from being it.
            let (bytes, apart) = match (content, source_path) {
                (Some(content), None) if source_sha256.is_none() => (content.bytes(system)?, None),
                (None, Some(source_path)) if absolute(&source_path) => {
                    let (bytes, identity) = source(&system.path(&source_path), &source_path)?;
                    if source_sha256.as_ref().is_some_and(|expected| sha256(&bytes) != *expected) {
                        return Err(Failure::new("file.source_mismatch", format!("{source_path} does not hash to source_sha256")));
                    }
                    (bytes, Some(identity))
                }
                _ => return Err(invalid("file content: exactly one of content and source_path")),
            };
            let alias = || Failure::new("file.source_alias", format!("{path} is the source file"));
            let failed_or_alias = |error: std::io::Error| if fs::Alias::is(&error) { alias() } else { failed(error.to_string()) };
            let ids = owner.ids(system, "file.ensure_failed")?;
            if let Some(from) = &from_sha256 {
                let live = fs::read(&dest).map_err(|error| failed(error.to_string()))?;
                // A guard names bytes the file must still hold: a missing file holds none of them.
                if live.as_ref().is_none_or(|(current, _)| *current != bytes && sha256(current) != *from) {
                    return Err(Failure::new("owned_revision_conflict", format!("{path} changed outside this render")));
                }
            }
            let changed = fs::ensure_apart(&dest, &bytes, ids, apart).map_err(failed_or_alias)?;
            match fs::read_held(&dest).map_err(|error| failed(error.to_string()))? {
                Some((_, _, identity)) if apart == Some(identity) => return Err(alias()),
                Some((current, held, _)) if current == bytes && held == ids => {}
                _ => return Err(failed(format!("{path} read-back"))),
            }
            Ok(u32::from(changed))
        }
        Input::AccountFile { path, content, user, uid, mode } => {
            let mode = crate::mode(&mode).filter(|mode| mode & !0o777 == 0).ok_or_else(|| invalid("account file mode"))?;
            crate::account_file::ensure(system, &path, &user, uid, mode, &content)
        }
        Input::Metadata { path, owner } => {
            if !absolute(&path) || !owner.valid() {
                return Err(invalid("metadata"));
            }
            let ids = owner.ids(system, "file.ensure_failed")?;
            ensure_metadata(&system.path(&path), ids).map_err(|error| failed(error.to_string()))
        }
        Input::Directory { path, owner } => {
            if !absolute(&path) || !owner.valid() {
                return Err(invalid("directory"));
            }
            let ids = owner.ids(system, "file.ensure_failed")?;
            let dest = system.path(&path);
            let mut changes = 0;
            match stdfs::symlink_metadata(&dest) {
                Ok(meta) if meta.file_type().is_dir() => {}
                // A link, even to a folder, or a file in the folder's place is not the folder: nothing behind it changes.
                Ok(_) => return Err(failed(format!("{path} is not a folder"))),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    stdfs::create_dir_all(&dest).map_err(|error| failed(error.to_string()))?;
                    changes += 1;
                }
                Err(error) => return Err(failed(error.to_string())),
            }
            // Owner and mode change through the folder itself, opened without following a link.
            let folder = stdfs::File::options().read(true).custom_flags(fs::NOFOLLOW | DIRECTORY).open(&dest).map_err(|error| failed(error.to_string()))?;
            let meta = folder.metadata().map_err(|error| failed(error.to_string()))?;
            if (meta.uid(), meta.gid()) != (ids.uid, ids.gid) {
                fchown(&folder, Some(ids.uid), Some(ids.gid)).map_err(|error| failed(error.to_string()))?;
                changes += 1;
            }
            if meta.mode() & 0o7777 != ids.mode {
                folder.set_permissions(stdfs::Permissions::from_mode(ids.mode)).map_err(|error| failed(error.to_string()))?;
                changes += 1;
            }
            let held = stdfs::symlink_metadata(&dest).map_err(|error| failed(error.to_string()))?;
            if !held.file_type().is_dir() || (held.uid(), held.gid(), held.mode() & 0o7777) != (ids.uid, ids.gid, ids.mode) {
                return Err(failed(format!("{path} read-back")));
            }
            Ok(changes)
        }
        Input::Link { path, target, user, group } => {
            if !absolute(&path) || target.is_empty() || target.contains(['\n', '\0']) || !crate::NAME.is_match(&user) || !crate::NAME.is_match(&group) {
                return Err(invalid("link"));
            }
            let uid = system.user(&user).map_err(failed)?;
            let gid = system.group(&group).map_err(failed)?;
            link(system, &system.path(&path), &target, uid, gid).map_err(failed)
        }
        Input::Absent { path, recursive, from_revision } => {
            if let Some(revision) = from_revision {
                let mode = crate::mode(&revision.mode).filter(|_| !recursive).ok_or_else(|| invalid("guarded absence"))?;
                let ids = crate::Ids { uid: revision.uid, gid: revision.gid, mode };
                return conditional::delete_file(system, &path, &revision.sha256, Some(ids));
            }
            if !absolute(&path) {
                return Err(invalid("absent"));
            }
            let dest = system.path(&path);
            let meta = match stdfs::symlink_metadata(&dest) {
                Ok(meta) => meta,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
                Err(error) => return Err(failed(error.to_string())),
            };
            let removed = if meta.file_type().is_dir() {
                if recursive { stdfs::remove_dir_all(&dest) } else { stdfs::remove_dir(&dest) }
            } else {
                stdfs::remove_file(&dest)
            };
            removed.map_err(|error| failed(error.to_string()))?;
            Ok(1)
        }
    }
}

fn ensure_metadata(path: &Path, ids: crate::Ids) -> std::io::Result<u32> {
    use rustix::fs::{openat2, Mode, OFlags, ResolveFlags, CWD};

    let open = |flags| openat2(CWD, path, flags | OFlags::CLOEXEC, Mode::empty(), ResolveFlags::NO_SYMLINKS)
        .map(stdfs::File::from);
    let entry = open(OFlags::PATH)?;
    let before = entry.metadata()?;
    let identity = |meta: &stdfs::Metadata| (meta.dev(), meta.ino(), meta.uid());
    if !before.is_file() || before.uid() != ids.uid {
        return Err(std::io::Error::other("expected an existing regular file owned by the requested user"));
    }
    let file = stdfs::File::options().read(true).open(format!("/proc/self/fd/{}", std::os::fd::AsRawFd::as_raw_fd(&entry)))?;
    let changed = before.gid() != ids.gid || before.mode() & 0o7777 != ids.mode;
    if changed {
        if before.gid() != ids.gid {
            fchown(&file, None, Some(ids.gid))?;
        }
        file.set_permissions(stdfs::Permissions::from_mode(ids.mode))?;
    }
    let after = open(OFlags::PATH)?.metadata()?;
    if identity(&before) != identity(&after) || (after.gid(), after.mode() & 0o7777) != (ids.gid, ids.mode) {
        return Err(std::io::Error::other("file metadata read-back differs"));
    }
    Ok(u32::from(changed))
}

/// Converges the path inside the instance through `incus file`, and answers 1 for a write or a removal and 0 when the path
/// already holds what the order names. It first reads what the entry itself is ([`At::kind`]): a final link is never
/// followed, written through or reported gone.
///
/// A file is read with `incus file pull --archive`, which keeps its owner and mode: when its digest, uid, gid and mode all
/// match, nothing is written. Otherwise it is pushed and read back the same way, and all four must match. A folder's own
/// owner and mode have no such read, so a folder that is there answers 0 without a check; a missing one is made in a parent
/// folder, and its owner and mode are read back from its empty copy.
///
/// # Errors
///
/// `host.input_invalid` for a name, path, mode or member outside the admitted shape; `file.input_invalid` for a folder to
/// remove without `recursive`; the source and blob failures of the content; `file.ensure_failed` for a failed `incus file`
/// call or read-back, a link or another type than the one asked for, and a parent that is not a folder.
fn file_in(system: &impl System, input: &serde_json::Value) -> Result<u32, Failure> {
    if !objects(input, &[&["at"], &["at", "instance"], &["owner"], &["content"], &["content", "blob"]]) {
        return Err(invalid("at, owner and content are objects"));
    }
    let input: InInput = parse(input)?;
    let failed = |detail: String| Failure::new("file.ensure_failed", detail);
    let parent = |at: &At, path: &str| -> Result<(), Failure> {
        match path.rsplit_once('/') {
            Some(("", _)) => Ok(()),
            Some((parent, _)) if at.kind(system, parent).map_err(failed)? == Some(Kind::Folder) => Ok(()),
            _ => Err(failed(format!("the parent of {path} is not a folder"))),
        }
    };
    match input {
        InInput::File { at, path, content, source_sha256, owner, private } => {
            let digest = source_sha256.as_ref().is_some_and(|digest| !DIGEST.is_match(digest));
            let (true, true, false, Some(mode)) = (at.valid(), absolute(&path), digest, owner.bits()) else {
                return Err(invalid("file"));
            };
            let bytes = match content {
                InContent::Blob(blob) if private && source_sha256.is_none() && mode == 0o600 => blob.private_bytes(system)?,
                InContent::Blob(blob) if !private && source_sha256.is_none() => blob.bytes(system)?,
                InContent::Node(NodeFile { node_file }) if !private && absolute(&node_file) => {
                    let (bytes, _) = source(&system.path(&node_file), &node_file)?;
                    if source_sha256.as_ref().is_some_and(|expected| sha256(&bytes) != *expected) {
                        return Err(Failure::new("file.source_mismatch", format!("{node_file} does not hash to source_sha256")));
                    }
                    bytes
                }
                _ => return Err(invalid("file content")),
            };
            let wanted = Held { sha256: sha256(&bytes), uid: owner.uid, gid: owner.gid, mode };
            match at.kind(system, &path).map_err(failed)? {
                Some(Kind::File) => {
                    if at.held(system, &path).map_err(failed)?.as_ref() == Some(&wanted) {
                        return Ok(0);
                    }
                }
                Some(kind) => return Err(failed(format!("{path} is a {kind:?}, not a file"))),
                None => parent(&at, &path)?,
            }
            at.push(system, &path, &bytes, owner.uid, owner.gid, mode).map_err(failed)?;
            if at.kind(system, &path).map_err(failed)? != Some(Kind::File) || at.held(system, &path).map_err(failed)? != Some(wanted) {
                return Err(failed(format!("{path} read-back")));
            }
            Ok(1)
        }
        InInput::Move { at, path, staged, sha256, uid, gid } => {
            crate::guest_file_move::publish(system, &at, &path, &staged, &sha256, uid, gid)
        }
        InInput::Link { at, path, target } => {
            if !at.valid() || !crate::bounded(&path) || !stored_link_target(&target) {
                return Err(invalid("link"));
            }
            let replace = match at.kind(system, &path).map_err(failed)? {
                Some(Kind::Link) => true,
                None => false,
                Some(kind) => return Err(failed(format!("{path} is a {kind:?}, not a link"))),
            };
            let wanted = Some(target.as_str());
            if replace && at.link(system, &path).map_err(failed)?.as_deref() == wanted {
                return Ok(0);
            }
            parent(&at, &path)?;
            at.make_link(system, &path, &target, replace).map_err(failed)?;
            if at.link(system, &path).map_err(failed)?.as_deref() != wanted {
                return Err(failed(format!("{path} read-back")));
            }
            Ok(1)
        }
        InInput::Directory { at, path, owner } => {
            let (true, true, Some(mode)) = (at.valid(), absolute(&path), owner.bits()) else {
                return Err(invalid("directory"));
            };
            match at.kind(system, &path).map_err(failed)? {
                Some(Kind::Folder) => return Ok(0),
                Some(kind) => return Err(failed(format!("{path} is a {kind:?}, not a folder"))),
                None => parent(&at, &path)?,
            }
            at.directory(system, &path, owner.uid, owner.gid, mode).map_err(failed)?;
            if at.kind(system, &path).map_err(failed)? != Some(Kind::Folder) || at.folder(system, &path).map_err(failed)? != (owner.uid, owner.gid, mode) {
                return Err(failed(format!("{path} read-back")));
            }
            Ok(1)
        }
        InInput::Absent { at, path, recursive } => {
            if !at.valid() || !absolute(&path) {
                return Err(invalid("absent"));
            }
            match at.kind(system, &path).map_err(failed)? {
                None => return Ok(0),
                Some(Kind::Folder) if !recursive => return Err(Failure::new("file.input_invalid", format!("{path} is a folder and recursive is not set"))),
                Some(Kind::Folder) => at.delete_tree(system, &path).map_err(failed)?,
                Some(_) => at.delete(system, &path).map_err(failed)?,
            }
            if at.kind(system, &path).map_err(failed)?.is_some() {
                return Err(failed(format!("{path} read-back")));
            }
            Ok(1)
        }
    }
}

/// Incus normalizes link targets. Accept paths that retain their spelling when written.
fn stored_link_target(target: &str) -> bool {
    if target.is_empty() || target.len() > 4096 || target.contains(['\0', '\n']) {
        return false;
    }
    if target == "/" || target == "." {
        return true;
    }
    let absolute = target.starts_with('/');
    let mut named = false;
    target.strip_prefix('/').unwrap_or(target).split('/').all(|part| match part {
        "" | "." => false,
        ".." => !absolute && !named,
        _ => {
            named = true;
            true
        }
    })
}

/// The bytes and identity of the plain file at `source`, opened without following a link. A source that cannot be read
/// fails; only a missing one answers `file.source_missing`.
fn source(source: &Path, shown: &str) -> Result<(Vec<u8>, fs::Identity), Failure> {
    let failed = |error: std::io::Error| Failure::new("file.ensure_failed", format!("{shown}: {error}"));
    let missing = || Failure::new("file.source_missing", format!("{shown} is missing"));
    let linked = || Failure::new("file.source_link", format!("{shown} is a link"));
    let not_file = || Failure::new("file.source_not_file", format!("{shown} is not a plain file"));
    match stdfs::symlink_metadata(source) {
        Ok(meta) if meta.file_type().is_symlink() => return Err(linked()),
        Ok(meta) if !meta.file_type().is_file() => return Err(not_file()),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(missing()),
        Err(error) => return Err(failed(error)),
    }
    // The path can change between the look and the open: the open itself refuses a link, and the opened file must be plain.
    let mut stream = stdfs::File::options().read(true).custom_flags(fs::NOFOLLOW | NONBLOCK).open(source).map_err(|error| match error.raw_os_error() {
        Some(LOOP) => linked(),
        _ if error.kind() == std::io::ErrorKind::NotFound => missing(),
        _ => failed(error),
    })?;
    let held = stream.metadata().map_err(failed)?;
    if !held.file_type().is_file() {
        return Err(not_file());
    }
    let mut content = Vec::new();
    stream.read_to_end(&mut content).map_err(failed)?;
    Ok((content, (held.dev(), held.ino())))
}

fn link(system: &impl System, dest: &Path, target: &str, uid: u32, gid: u32) -> Result<u32, String> {
    let mut changes = 0;
    let current = stdfs::symlink_metadata(dest).ok();
    let points = current.as_ref().is_some_and(|meta| meta.file_type().is_symlink()) && stdfs::read_link(dest).is_ok_and(|link| link == Path::new(target));
    if !points {
        if current.as_ref().is_some_and(stdfs::Metadata::is_dir) {
            stdfs::remove_dir(dest).map_err(|error| error.to_string())?;
        }
        let (temporary, ()) = fs::scratch(dest, "link", |path| std::os::unix::fs::symlink(target, path)).map_err(|error| error.to_string())?;
        if let Err(error) = stdfs::rename(&temporary, dest) {
            let _ = stdfs::remove_file(&temporary);
            return Err(error.to_string());
        }
        changes += 1;
    }
    let meta = stdfs::symlink_metadata(dest).map_err(|error| error.to_string())?;
    if (meta.uid(), meta.gid()) != (uid, gid) {
        system.lchown(dest, uid, gid)?;
        changes += 1;
    }
    Ok(changes)
}
