//! `file.ensure`: one file, folder or link, with its owner and mode, or its absence. Lifted from `Site::file`, `Site::link`
//! and `replace` of the route family. A file's content is a blob, or the bytes of another plain file on the same host.
//!
//! With `at`, the path is inside one Incus instance on the Node, reached through `incus file` alone ([`crate::at`]): a file
//! with a numeric owner and content from a blob or a plain file on the Node (`node_file`), a folder, a link, or the absence of
//! any of them.

use std::fs as stdfs;
use std::io::Read as _;
use std::os::unix::fs::{fchown, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::Path;

use serde::Deserialize;

use crate::at::{objects, At, Held, Ids, Kind};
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
    },
    /// A folder, made with its parents when missing.
    Directory { path: String, owner: Owner },
    /// A link to `target`, replaced atomically when it differs; an empty folder in its place is removed, a full one fails.
    Link { path: String, target: String, user: String, group: String },
    /// Nothing at the path. A folder goes with its content only when `recursive` is set.
    Absent {
        path: String,
        #[serde(default)]
        recursive: bool,
    },
}

impl Input {
    /// `Ok` unless the Node path the order acts on, or below it for a recursive removal, is the executor's own configuration
    /// ([`crate::own`]).
    fn outside_own(&self, system: &impl System) -> Result<(), Failure> {
        match self {
            Self::File { path, .. } | Self::Directory { path, .. } | Self::Link { path, .. } | Self::Absent { path, recursive: false } => crate::own::outside(system, path, crate::own::Reach::Path),
            Self::Absent { path, recursive: true } => crate::own::outside(system, path, crate::own::Reach::Below),
        }
    }
}

/// What an order with `at` asks for inside the instance.
#[derive(Debug, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
enum InInput {
    /// A plain file with this content, owner and mode, written whole when any of them differs. A `node_file` must hash to
    /// `source_sha256` when it is set.
    File { at: At, path: String, content: InContent, source_sha256: Option<String>, owner: Ids },
    /// A folder, made with the owner and mode when missing; its parent must be a folder. A folder that is there answers 0
    /// without an owner or mode check.
    Directory { at: At, path: String, owner: Ids },
    /// A link to `target`, made with `incus file create --type=symlink --force` when nothing is there or a link there points
    /// elsewhere; its parent must be a folder. A file or a folder in its place fails, and nothing changes.
    Link { at: At, path: String, target: String },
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
    input.outside_own(system)?;
    let failed = |detail: String| Failure::new("file.ensure_failed", detail);
    match input {
        Input::File { path, content, source_path, source_sha256, owner, from_sha256 } => {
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
        Input::Absent { path, recursive } => {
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
        InInput::File { at, path, content, source_sha256, owner } => {
            let digest = source_sha256.as_ref().is_some_and(|digest| !DIGEST.is_match(digest));
            let (true, true, false, Some(mode)) = (at.valid(), absolute(&path), digest, owner.bits()) else {
                return Err(invalid("file"));
            };
            let bytes = match content {
                InContent::Blob(blob) if source_sha256.is_none() => blob.bytes(system)?,
                InContent::Node(NodeFile { node_file }) if absolute(&node_file) => {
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
        InInput::Link { at, path, target } => {
            if !at.valid() || !crate::bounded(&path) || !link_target(&target) {
                return Err(invalid("link"));
            }
            // Only a destination the Node's link policy names: a missing or unsafe policy admits none.
            if !crate::policy::admits(system, &path).map_err(failed)? {
                return Err(invalid("link: a destination the Node's link policy does not name"));
            }
            link_in(system, &at, &path, &target).map_err(failed)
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

/// The steps of [`link_in`] after which a test can stop the order as a crash would.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LinkStep {
    /// The new link is at the staging name.
    Staged,
    /// The exchange put the old link at the staging name.
    Exchanged,
}

/// What a test runs at a step of [`link_in`]; `true` stops the order there and leaves every entry as it is.
#[cfg(test)]
pub(crate) type StepHook = std::boxed::Box<dyn Fn(LinkStep) -> bool>;

#[cfg(test)]
thread_local! {
    /// The [`StepHook`] of this test thread.
    pub(crate) static LINK_STEP: std::cell::RefCell<Option<StepHook>> = std::cell::RefCell::new(None);
}

/// Whether a test stops the order at `step`; never outside the tests.
fn stopped(step: LinkStep) -> bool {
    #[cfg(test)]
    if LINK_STEP.with(|hook| hook.borrow().as_ref().is_some_and(|hook| hook(step))) {
        return true;
    }
    let _ = step;
    false
}

/// Converges the link at `path` inside a verified local container ([`At::guest`]) to `target`, and answers 1 for a change and
/// 0 when it already points there. Its parent opens from the init's root with no link on the way, the parent itself included,
/// and no mount crossed, so the folder is the one `path` names. Through that folder's descriptor, before anything else, a
/// link at the one staging name of `path` ([`crate::guest::staging`]) is removed: what an interrupted order left there. The
/// entry itself is then read with `readlinkat`, and anything but a link or nothing there fails and nothing changes.
///
/// The new link is made at the staging name with `symlinkat`, which fails for a name that is there. That entry is opened
/// `O_PATH | O_NOFOLLOW` and must be the link just made ([`crate::guest::own_link`]); it takes the owner of the container's
/// `/`, its root as `incus file` made links, through that descriptor (`fchownat(AT_EMPTY_PATH)`), never by name. It moves into
/// place with `renameat2`: `RENAME_NOREPLACE` where nothing was, else `RENAME_EXCHANGE`, after which the entry it took the
/// place of, now at the staging name, must be a link, or the exchange is undone and the call fails. The old link goes, the
/// folder is synced, the target is read back as bytes, and the init's pid is read again.
fn link_in(system: &impl System, at: &At, path: &str, target: &str) -> Result<u32, String> {
    use rustix::fs::{AtFlags, RenameFlags};
    let (parent, leaf) = crate::guest::split(path).ok_or_else(|| format!("{path} has no parent"))?;
    let guest = at.guest(system)?;
    let folder = guest.folder(parent)?.ok_or_else(|| format!("the parent of {path} is not there"))?;
    let staging = crate::guest::staging(leaf);
    crate::guest::clear_link(&folder, &staging)?;
    let changed = match crate::guest::read_link(&folder, leaf)? {
        Err(kind) => return Err(format!("{path} is a {kind}, not a link")),
        Ok(Some(held)) if held == target.as_bytes() => 0,
        Ok(held) => {
            let (uid, gid) = guest.root_owner()?;
            rustix::fs::symlinkat(target, &folder, staging.as_str()).map_err(|error| format!("{staging}: {error}"))?;
            if stopped(LinkStep::Staged) {
                return Err(format!("{path}: stopped after the link was staged"));
            }
            // Only a link goes: a second name of another link put in its place loses that name alone.
            let undo = |error: String| {
                let _ = crate::guest::clear_link(&folder, &staging);
                error
            };
            let staged = crate::guest::own_link(&folder, &staging, target).map_err(undo)?;
            rustix::fs::chownat(&staged, "", Some(rustix::fs::Uid::from_raw(uid)), Some(rustix::fs::Gid::from_raw(gid)), AtFlags::EMPTY_PATH)
                .map_err(|error| undo(format!("{staging}: {error}")))?;
            let flags = if held.is_some() { RenameFlags::EXCHANGE } else { RenameFlags::NOREPLACE };
            rustix::fs::renameat_with(&folder, staging.as_str(), &folder, leaf, flags).map_err(|error| undo(format!("{path}: {error}")))?;
            if stopped(LinkStep::Exchanged) {
                return Err(format!("{path}: stopped after the exchange"));
            }
            if held.is_some() {
                // The entry now at the staging name is the one replaced: it must still be a link.
                if !matches!(crate::guest::read_link(&folder, &staging), Ok(Ok(Some(_)))) {
                    let _ = rustix::fs::renameat_with(&folder, staging.as_str(), &folder, leaf, RenameFlags::EXCHANGE);
                    let _ = crate::guest::clear_link(&folder, &staging);
                    return Err(format!("{path} changed during the call and is not a link"));
                }
                crate::guest::clear_link(&folder, &staging)?;
            }
            crate::guest::sync(&folder)?;
            1
        }
    };
    let back = crate::guest::read_link(&folder, leaf)?;
    at.still(system, &guest)?;
    if back != Ok(Some(target.as_bytes().to_vec())) {
        return Err(format!("{path} read-back"));
    }
    Ok(changed)
}

/// Whether `incus file create` keeps `target` as it is spelled: 1 to 4095 bytes, no NUL or line break, no leading `-`, and in
/// its clean form, so the client's path cleaning changes nothing: no empty or `.` component, no trailing `/`, and `..` only
/// as the leading components of a relative target.
fn link_target(target: &str) -> bool {
    let relative = !target.starts_with('/');
    let parts: Vec<&str> = target.split('/').skip(usize::from(!relative)).collect();
    let leading = parts.iter().take_while(|part| **part == "..").count();
    (1..=4095).contains(&target.len())
        && !target.contains(['\0', '\n'])
        && !target.starts_with('-')
        && parts.iter().all(|part| !part.is_empty() && *part != ".")
        && parts.iter().skip(if relative { leading } else { 0 }).all(|part| *part != "..")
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
