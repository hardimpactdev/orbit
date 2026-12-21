//! Staging of `Commander CEF Host.app` outside Commander's own bundle, so a running host keeps
//! spawning Chromium processes after `Commander.app` is replaced or deleted.
//!
//! - **Where.** [`crate::AppChannel::staged_host_dir`]: `<release CEF root>/host-staged` or
//!   `<dev CEF root>/host-staged-dev`. That directory must be this user's private (`0o700`) real
//!   directory, and the directories on the way to it this user's real directories that group and
//!   others can't write, up to a root-owned one ([`crate::official::check_staging_dir`]). It holds
//!   `staging.lock`, the staged `Commander CEF Host.app` and, only while a copy is under way,
//!   `.stage-<pid>-<nonce>/`.
//! - **Lock.** `staging.lock` (`O_CREAT | O_NOFOLLOW`, `0o600`, this user's single-link regular
//!   file) is held shared by every host that runs from the staged copy and by the Commander
//!   launching one, and exclusively only by a Commander replacing it. The launch hands its shared
//!   lock to the host as an inherited descriptor (`--staging-lock-fd`), so the lock, bound to
//!   that one open file description, is held without a gap even if Commander dies before the
//!   host is `READY`. A replacement takes the lock with `LOCK_EX | LOCK_NB` and fails cleanly,
//!   touching nothing, while any host still runs from the staged copy.
//! - **Reuse.** Under the shared lock a staged copy that still matches is used as it is: for
//!   Release the final path verifies in full ([`crate::official::verify_staged_official_cef_host`])
//!   with Commander's pinned host code directory hash and archive digest; for Dev it holds
//!   exactly the source bundle's files with the same SHA-256 digests, single-linked, no symlink
//!   leaving the bundle and no official helpers.
//! - **Replace.** Under the exclusive lock: stale `.stage-*` directories go, the source bundle is
//!   cloned with `clonefile(CLONE_NOFOLLOW)` (only on `EXDEV` copied file by file into new
//!   single-link files; never hardlinked) into a fresh `.stage-*` directory, the candidate is
//!   verified, then swapped into place with no moment where the final path is missing (`rename`
//!   when there is none yet, else `renamex_np(RENAME_SWAP)`) and the old copy removed. The lock
//!   then goes back to shared and the final path is verified again.
//! - Nothing here re-signs anything: the staged copy is byte for byte the signed source.

use crate::WebError;
use crate::official::{
    self, CefHostPins, OFFICIAL_CEF_HOST_APP_NAME, OFFICIAL_HELPER_BIN_NAME,
    OFFICIAL_HOST_BIN_NAME, OFFICIAL_RENDERER_BIN_NAME, SignatureVerifier, ZipBounds,
};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::{AsFd, AsRawFd as _, BorrowedFd, FromRawFd as _, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{
    DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _,
};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// The lock file in the staging directory.
pub const STAGING_LOCK_FILE: &str = "staging.lock";
/// Prefix of a copy under way in the staging directory.
const STAGE_PREFIX: &str = ".stage-";
/// `clonefile` flag: do not follow a symlink at the source.
const CLONE_NOFOLLOW: u32 = 0x0001;
/// How long a launch waits for a shared lock a replacement holds.
const SHARED_LOCK_WAIT: Duration = Duration::from_secs(30);
/// How often it looks again.
const LOCK_POLL: Duration = Duration::from_millis(25);
/// How many times a launch stages before giving up on a racing replacement.
const STAGE_ATTEMPTS: usize = 3;

/// A held `staging.lock`: one open file description holding `LOCK_SH` (or, while a copy is
/// replaced, `LOCK_EX`).
#[derive(Debug)]
pub struct StagingLock {
    file: File,
}

impl StagingLock {
    /// The descriptor, for handing to the host.
    #[must_use]
    pub fn as_fd(&self) -> BorrowedFd<'_> {
        self.file.as_fd()
    }
}

fn flock(fd: RawFd, operation: libc::c_int) -> io::Result<()> {
    loop {
        // SAFETY: `fd` is an open descriptor borrowed for the call; `flock` reads nothing else.
        if unsafe { libc::flock(fd, operation) } == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

fn would_block(err: &io::Error) -> bool {
    err.raw_os_error() == Some(libc::EWOULDBLOCK)
}

/// Requires an open lock file to be this user's private, single-link regular file.
fn check_lock_file(file: &File, path: &Path) -> Result<(), WebError> {
    let meta = file.metadata()?;
    if !meta.file_type().is_file()
        || meta.uid() != crate::ipc::own_euid()
        || meta.nlink() != 1
        || meta.mode() & 0o077 != 0
    {
        return Err(WebError::Integrity(format!(
            "{} must be this user's private, single-link regular file",
            path.display()
        )));
    }
    Ok(())
}

/// Opens (creating it if needed) `staging.lock` in `stage_dir`, without following a symlink.
fn open_lock(stage_dir: &Path) -> Result<File, WebError> {
    let path = stage_dir.join(STAGING_LOCK_FILE);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)
        .map_err(|err| WebError::Integrity(format!("cannot open {}: {err}", path.display())))?;
    check_lock_file(&file, &path)?;
    Ok(file)
}

/// Takes `LOCK_SH` on `file`, waiting while a replacement holds `LOCK_EX`.
fn lock_shared(file: &File, cancel: Option<&AtomicBool>) -> Result<(), WebError> {
    let deadline = Instant::now() + SHARED_LOCK_WAIT;
    loop {
        match flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) {
            Ok(()) => return Ok(()),
            Err(err) if would_block(&err) => {}
            Err(err) => return Err(err.into()),
        }
        if cancel.is_some_and(|cancel| cancel.load(Ordering::Acquire)) {
            return Err(WebError::Runtime("the CEF host start was cancelled".into()));
        }
        if Instant::now() >= deadline {
            return Err(contention(
                "another Commander kept the CEF host staging lock".into(),
            ));
        }
        std::thread::sleep(LOCK_POLL);
    }
}

/// Makes sure `stage_dir` exists as this user's private directory and that it and its ancestors
/// pass [`official::check_staging_dir`]. Missing ancestors are created `0o700`; an existing
/// staging directory is never repaired, only refused.
pub(crate) fn prepare_stage_dir(stage_dir: &Path) -> Result<(), WebError> {
    if !stage_dir.is_absolute() {
        return Err(WebError::Integrity(format!(
            "CEF host staging directory {} must be absolute",
            stage_dir.display()
        )));
    }
    if let Some(parent) = stage_dir.parent()
        && fs::symlink_metadata(parent).is_err()
    {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    match fs::symlink_metadata(stage_dir) {
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            match fs::DirBuilder::new().mode(0o700).create(stage_dir) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err.into()),
            }
        }
        Err(err) => return Err(err.into()),
    }
    official::check_staging_dir(stage_dir)
}

/// How a staged copy is checked.
pub(crate) enum StageCheck<'a> {
    /// A development bundle: the same files as the source, digest for digest.
    Dev,
    /// An official bundle: full verification against Commander's pins.
    Release {
        pins: &'a CefHostPins,
        bounds: ZipBounds,
        verifier: &'a dyn SignatureVerifier,
    },
}

impl std::fmt::Debug for StageCheck<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Dev => f.write_str("Dev"),
            Self::Release { pins, .. } => f
                .debug_struct("Release")
                .field("host_cdhash", &pins.host_cdhash)
                .finish_non_exhaustive(),
        }
    }
}

/// Copies a bundle directory tree from `src` to a `dst` that does not exist yet.
pub(crate) type Cloner = fn(&Path, &Path) -> io::Result<()>;

fn c_path(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains a NUL byte"))
}

/// `clonefile(src, dst, CLONE_NOFOLLOW)`: an APFS clone of the whole tree, each file a new inode.
pub(crate) fn clonefile_nofollow(src: &Path, dst: &Path) -> io::Result<()> {
    let src = c_path(src)?;
    let dst = c_path(dst)?;
    // SAFETY: both pointers are NUL-terminated strings that outlive the call.
    if unsafe { libc::clonefile(src.as_ptr(), dst.as_ptr(), CLONE_NOFOLLOW) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Whether a symlink at `link` (relative to `root`) pointing at `target` stays inside `root`.
fn symlink_stays_inside(link: &Path, target: &Path) -> bool {
    if target.is_absolute() {
        return false;
    }
    // Depth of the directory holding the link, below the root.
    let mut depth = link.components().count().saturating_sub(1);
    for component in target.components() {
        match component {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir => {
                if depth == 0 {
                    return false;
                }
                depth -= 1;
            }
            Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    true
}

/// Copies `src` into a new `dst`, file by file into new single-link files, refusing symlinks
/// that leave the tree. Used only when the clone crosses volumes (`EXDEV`).
fn copy_tree(src: &Path, dst: &Path) -> io::Result<()> {
    fn walk(root: &Path, src: &Path, dst: &Path) -> io::Result<()> {
        let meta = fs::symlink_metadata(src)?;
        fs::DirBuilder::new()
            .mode(meta.mode() & 0o755)
            .create(dst)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            let from = entry.path();
            let to = dst.join(entry.file_name());
            let kind = entry.file_type()?;
            if kind.is_dir() {
                walk(root, &from, &to)?;
            } else if kind.is_file() {
                let mode = fs::symlink_metadata(&from)?.mode() & 0o755;
                let mut reader = File::open(&from)?;
                let mut writer = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(mode)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(&to)?;
                io::copy(&mut reader, &mut writer)?;
                writer.sync_all()?;
                fs::set_permissions(&to, fs::Permissions::from_mode(mode))?;
            } else if kind.is_symlink() {
                let target = fs::read_link(&from)?;
                let relative = from.strip_prefix(root).unwrap_or(&from);
                if !symlink_stays_inside(relative, &target) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("symlink {} leaves the bundle", from.display()),
                    ));
                }
                std::os::unix::fs::symlink(&target, &to)?;
            } else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{} is not a file, directory or symlink", from.display()),
                ));
            }
        }
        Ok(())
    }
    walk(src, src, dst)
}

/// Clones `src` to `dst` with `cloner`, copying instead only when it reports `EXDEV`.
fn clone_bundle(src: &Path, dst: &Path, cloner: Cloner) -> Result<(), WebError> {
    match cloner(src, dst) {
        Ok(()) => Ok(()),
        Err(err) if err.raw_os_error() == Some(libc::EXDEV) => {
            // A partial clone must not be mixed into the copy.
            if fs::symlink_metadata(dst).is_ok() {
                fs::remove_dir_all(dst)?;
            }
            copy_tree(src, dst).map_err(|err| {
                WebError::Integrity(format!("cannot copy the CEF host bundle: {err}"))
            })
        }
        Err(err) => Err(WebError::Io(err)),
    }
}

/// One entry of a bundle tree.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Entry {
    Dir,
    File { sha256: [u8; 32], mode: u32 },
    Symlink(PathBuf),
}

/// Every entry under `root`, keyed by relative path. With `staged`, files must be single-link
/// and nothing may be writable by group or others.
fn manifest(root: &Path, staged: bool) -> Result<BTreeMap<PathBuf, Entry>, WebError> {
    fn walk(
        root: &Path,
        dir: &Path,
        staged: bool,
        out: &mut BTreeMap<PathBuf, Entry>,
    ) -> Result<(), WebError> {
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            let relative = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
            let meta = fs::symlink_metadata(&path)?;
            let kind = meta.file_type();
            if staged && !kind.is_symlink() && meta.mode() & 0o022 != 0 {
                return Err(WebError::Integrity(format!(
                    "staged CEF host entry {} is writable by group or others",
                    path.display()
                )));
            }
            if kind.is_dir() {
                out.insert(relative, Entry::Dir);
                walk(root, &path, staged, out)?;
            } else if kind.is_file() {
                if staged && meta.nlink() != 1 {
                    return Err(WebError::Integrity(format!(
                        "staged CEF host file {} must not be hardlinked",
                        path.display()
                    )));
                }
                let mut hasher = Sha256::new();
                io::copy(&mut File::open(&path)?, &mut hasher)?;
                out.insert(
                    relative,
                    Entry::File {
                        sha256: hasher.finalize().into(),
                        mode: meta.mode() & 0o777,
                    },
                );
            } else if kind.is_symlink() {
                let target = fs::read_link(&path)?;
                if !symlink_stays_inside(&relative, &target) {
                    return Err(WebError::Integrity(format!(
                        "CEF host symlink {} leaves the bundle",
                        path.display()
                    )));
                }
                out.insert(relative, Entry::Symlink(target));
            } else {
                return Err(WebError::Integrity(format!(
                    "unexpected CEF host entry {}",
                    path.display()
                )));
            }
        }
        Ok(())
    }
    let meta = fs::symlink_metadata(root)?;
    if !meta.file_type().is_dir() {
        return Err(WebError::Integrity(format!(
            "CEF host bundle {} must be a real directory",
            root.display()
        )));
    }
    let mut out = BTreeMap::new();
    walk(root, root, staged, &mut out)?;
    Ok(out)
}

/// Requires `staged` to hold exactly the development bundle `source`: the same entries, each
/// file with the same SHA-256 digest and mode, single-linked; `Contents/Info.plist` and
/// `Contents/MacOS/conn-cef-host` present and no official helpers.
pub(crate) fn verify_dev_copy(source: &Path, staged: &Path) -> Result<(), WebError> {
    let staged_files = manifest(staged, true)?;
    let macos = Path::new("Contents").join("MacOS");
    for required in [
        Path::new("Contents").join("Info.plist"),
        macos.join(OFFICIAL_HOST_BIN_NAME),
    ] {
        if !matches!(staged_files.get(&required), Some(Entry::File { .. })) {
            return Err(WebError::Integrity(format!(
                "staged CEF host {} has no {}",
                staged.display(),
                required.display()
            )));
        }
    }
    for helper in [OFFICIAL_HELPER_BIN_NAME, OFFICIAL_RENDERER_BIN_NAME] {
        if staged_files.contains_key(&macos.join(helper)) {
            return Err(WebError::Integrity(format!(
                "a development CEF host must not carry the official {helper}"
            )));
        }
    }
    if manifest(source, false)? != staged_files {
        return Err(WebError::Integrity(format!(
            "staged CEF host {} does not match {}",
            staged.display(),
            source.display()
        )));
    }
    Ok(())
}

/// Verifies the final staged copy in `stage_dir`.
fn verify_final(source: &Path, stage_dir: &Path, check: &StageCheck<'_>) -> Result<(), WebError> {
    official::check_staging_dir(stage_dir)?;
    let final_bundle = stage_dir.join(OFFICIAL_CEF_HOST_APP_NAME);
    match check {
        StageCheck::Dev => verify_dev_copy(source, &final_bundle),
        StageCheck::Release {
            pins,
            bounds,
            verifier,
        } => {
            official::verify_staged_official_cef_host(stage_dir, pins, *bounds, *verifier).map(drop)
        }
    }
}

/// Verifies a candidate copy at `candidate`, wherever it is.
fn verify_candidate(
    source: &Path,
    candidate: &Path,
    check: &StageCheck<'_>,
) -> Result<(), WebError> {
    // Every file is a new single-link inode, whatever the check.
    manifest(candidate, true)?;
    match check {
        StageCheck::Dev => verify_dev_copy(source, candidate),
        StageCheck::Release {
            pins,
            bounds,
            verifier,
        } => official::verify_cef_host_candidate(candidate, pins, *bounds, *verifier).map(drop),
    }
}

/// Removes every stale `.stage-*` entry of `stage_dir`. Only under `LOCK_EX`.
fn prune_stale(stage_dir: &Path) -> Result<(), WebError> {
    for entry in fs::read_dir(stage_dir)? {
        let entry = entry?;
        if !entry
            .file_name()
            .as_bytes()
            .starts_with(STAGE_PREFIX.as_bytes())
        {
            continue;
        }
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            fs::remove_dir_all(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
    }
    Ok(())
}

/// A fresh `.stage-<pid>-<nonce>` name.
fn stage_name() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{STAGE_PREFIX}{}-{nanos:x}{count:x}", std::process::id())
}

/// Moves `candidate` to `final_bundle` with no moment where the final path is missing: `rename`
/// when there is none yet, else an atomic `RENAME_SWAP`, after which `candidate` holds the old
/// copy.
fn swap_into_place(candidate: &Path, final_bundle: &Path) -> Result<(), WebError> {
    match fs::symlink_metadata(final_bundle) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            fs::rename(candidate, final_bundle)?;
            Ok(())
        }
        Err(err) => Err(err.into()),
        Ok(_) => {
            let from = c_path(candidate)?;
            let to = c_path(final_bundle)?;
            // SAFETY: both pointers are NUL-terminated strings that outlive the call.
            if unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_SWAP) } != 0 {
                return Err(io::Error::last_os_error().into());
            }
            Ok(())
        }
    }
}

/// A staged host ready to launch, and the shared lock that keeps it in place.
#[derive(Debug)]
pub struct StagedHost {
    /// `<stage dir>/Commander CEF Host.app/Contents/MacOS/conn-cef-host`.
    pub exe: PathBuf,
    /// `<stage dir>/Commander CEF Host.app`.
    pub bundle: PathBuf,
    /// `LOCK_SH` on `staging.lock`; hand it to the host.
    pub lock: StagingLock,
}

/// Stages `source` (a `Commander CEF Host.app`) in `stage_dir` (see the module docs).
pub(crate) fn stage_host_bundle(
    source: &Path,
    stage_dir: &Path,
    check: &StageCheck<'_>,
    cancel: Option<&AtomicBool>,
) -> Result<StagedHost, WebError> {
    stage_host_bundle_with(source, stage_dir, check, cancel, clonefile_nofollow)
}

/// [`stage_host_bundle`] with the cloner injected.
pub(crate) fn stage_host_bundle_with(
    source: &Path,
    stage_dir: &Path,
    check: &StageCheck<'_>,
    cancel: Option<&AtomicBool>,
    cloner: Cloner,
) -> Result<StagedHost, WebError> {
    prepare_stage_dir(stage_dir)?;
    let final_bundle = stage_dir.join(OFFICIAL_CEF_HOST_APP_NAME);
    let exe = final_bundle
        .join("Contents")
        .join("MacOS")
        .join(OFFICIAL_HOST_BIN_NAME);
    let mut last = None;
    for _ in 0..STAGE_ATTEMPTS {
        let file = open_lock(stage_dir)?;
        lock_shared(&file, cancel)?;
        if verify_final(source, stage_dir, check).is_ok() {
            return Ok(StagedHost {
                exe,
                bundle: final_bundle,
                lock: StagingLock { file },
            });
        }
        replace(source, stage_dir, &final_bundle, check, &file, cloner)?;
        // Back to shared: BSD `flock` releases before it relocks, so look again.
        flock(file.as_raw_fd(), libc::LOCK_SH)?;
        match verify_final(source, stage_dir, check) {
            Ok(()) => {
                return Ok(StagedHost {
                    exe,
                    bundle: final_bundle,
                    lock: StagingLock { file },
                });
            }
            Err(err) => last = Some(err),
        }
    }
    Err(last.unwrap_or_else(|| WebError::Runtime("the CEF host could not be staged".into())))
}

/// Replaces the staged copy under `LOCK_EX | LOCK_NB` (see the module docs).
fn replace(
    source: &Path,
    stage_dir: &Path,
    final_bundle: &Path,
    check: &StageCheck<'_>,
    file: &File,
    cloner: Cloner,
) -> Result<(), WebError> {
    match flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) {
        Ok(()) => {}
        Err(err) if would_block(&err) => {
            return Err(contention(format!(
                "a running CEF host still uses the staged copy in {}; it is not replaced",
                stage_dir.display()
            )));
        }
        Err(err) => return Err(err.into()),
    }
    // Another Commander may have staged a matching copy in between.
    if verify_final(source, stage_dir, check).is_ok() {
        return Ok(());
    }
    prune_stale(stage_dir)?;
    let stage = stage_dir.join(stage_name());
    fs::DirBuilder::new().mode(0o700).create(&stage)?;
    let candidate = stage.join(OFFICIAL_CEF_HOST_APP_NAME);
    let staged = clone_bundle(source, &candidate, cloner)
        .and_then(|()| verify_candidate(source, &candidate, check))
        .and_then(|()| swap_into_place(&candidate, final_bundle));
    // The `.stage-*` directory now holds nothing, a failed candidate or the old copy.
    let removed = fs::remove_dir_all(&stage);
    staged?;
    removed?;
    Ok(())
}

/// The start of every staging error that only means "someone else holds the staging lock right
/// now" ([`is_contention`]).
const CONTENTION_PREFIX: &str = "staging lock busy: ";

fn contention(why: String) -> WebError {
    WebError::Runtime(format!("{CONTENTION_PREFIX}{why}"))
}

/// Whether a staging error only means the staging lock is busy right now: a running host still
/// uses the staged copy a launch would replace (`LOCK_EX | LOCK_NB` found it held), or a
/// replacement kept the lock longer than a launch waits. Trying again later may succeed.
#[must_use]
pub fn is_contention(err: &WebError) -> bool {
    matches!(err, WebError::Runtime(why) if why.starts_with(CONTENTION_PREFIX))
}

/// Opens an existing `staging.lock` in `stage_dir` read-only, without following a symlink or
/// creating anything: `None` when the directory or the file does not exist.
fn open_lock_read_only(stage_dir: &Path) -> Result<Option<File>, WebError> {
    let path = stage_dir.join(STAGING_LOCK_FILE);
    match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(&path)
    {
        Ok(file) => {
            check_lock_file(&file, &path)?;
            Ok(Some(file))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(WebError::Integrity(format!(
            "cannot open {}: {err}",
            path.display()
        ))),
    }
}

/// Whether another open of `stage_dir`'s `staging.lock` could take it exclusively right now:
/// read-only (nothing is created; a missing directory or lock file is free), never blocks, and
/// releases at once whatever it takes.
///
/// # Errors
///
/// When the lock file exists but cannot be opened or is not this user's private single-link
/// regular file.
pub fn staging_lock_is_free(stage_dir: &Path) -> Result<bool, WebError> {
    let Some(file) = open_lock_read_only(stage_dir)? else {
        return Ok(true);
    };
    match flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) {
        Ok(()) => Ok(true),
        Err(err) if would_block(&err) => Ok(false),
        Err(err) => Err(err.into()),
    }
}

/// Whether the development copy staged in `stage_dir` still matches the bundle `source`,
/// checked read-only under `LOCK_SH` on an existing `staging.lock` (nothing is created, staged or
/// pruned): the staging directory checks, then exactly the source's files with the same
/// SHA-256 digests, single-linked, no symlink leaving the bundle and no official helpers
/// ([`verify_dev_copy`]), which covers `Contents/MacOS/conn-cef-host` and `Contents/Info.plist`.
/// `false` when nothing is staged or a replacement holds the lock exclusively.
///
/// # Errors
///
/// When the lock file exists but cannot be opened, or the lock cannot be probed.
pub fn staged_bundle_matches_source(source: &Path, stage_dir: &Path) -> Result<bool, WebError> {
    let Some(file) = open_lock_read_only(stage_dir)? else {
        return Ok(false);
    };
    match flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) {
        Ok(()) => {}
        // A replacement is under way: whatever is there now is not settled.
        Err(err) if would_block(&err) => return Ok(false),
        Err(err) => return Err(err.into()),
    }
    let matches = official::check_staging_dir(stage_dir).is_ok()
        && verify_dev_copy(source, &stage_dir.join(OFFICIAL_CEF_HOST_APP_NAME)).is_ok();
    // Dropping `file` releases the shared lock.
    drop(file);
    Ok(matches)
}

/// The shared staging lock a host adopted from `--staging-lock-fd`: held until it is dropped,
/// which the host does only on its way out.
#[derive(Debug)]
pub struct AdoptedStagingLock {
    _fd: OwnedFd,
}

static ADOPTED: AtomicBool = AtomicBool::new(false);

impl AdoptedStagingLock {
    /// Adopts the inherited descriptor `fd`: it must be `staging.lock` beside the bundle this
    /// executable runs from (same device and inode), this user's private regular file, and hold
    /// a shared lock; it is then marked close-on-exec so Chromium's own processes never inherit
    /// it. A process adopts at most one descriptor.
    ///
    /// # Errors
    ///
    /// [`WebError::Integrity`] when any check fails.
    pub fn adopt(fd: RawFd) -> Result<Self, WebError> {
        let exe = std::env::current_exe()?;
        let lock_path = exe
            .ancestors()
            .nth(4)
            .map(|stage_dir| stage_dir.join(STAGING_LOCK_FILE))
            .ok_or_else(|| {
                WebError::Integrity(format!("{} is not in a staged bundle", exe.display()))
            })?;
        Self::adopt_checked(fd, &lock_path)
    }

    /// [`AdoptedStagingLock::adopt`] against the lock file at `lock_path`.
    pub(crate) fn adopt_checked(fd: RawFd, lock_path: &Path) -> Result<Self, WebError> {
        if fd <= 2 {
            return Err(WebError::Integrity(format!(
                "--staging-lock-fd {fd} is a standard stream"
            )));
        }
        // SAFETY: `F_GETFD` only reads the descriptor table entry; an unused number fails with
        // `EBADF` and nothing else happens.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags < 0 {
            return Err(WebError::Integrity(format!(
                "--staging-lock-fd {fd} is not open: {}",
                io::Error::last_os_error()
            )));
        }
        {
            // SAFETY: `fd` is open (checked above) and stays open for this borrow: nothing in
            // this block closes it.
            let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
            let file = File::from(borrowed.try_clone_to_owned()?);
            check_lock_file(&file, lock_path)?;
            let ours = file.metadata()?;
            let expected = fs::symlink_metadata(lock_path).map_err(|err| {
                WebError::Integrity(format!("cannot inspect {}: {err}", lock_path.display()))
            })?;
            if ours.dev() != expected.dev() || ours.ino() != expected.ino() {
                return Err(WebError::Integrity(format!(
                    "--staging-lock-fd {fd} is not {}",
                    lock_path.display()
                )));
            }
            // The duplicate shares the open file description, whose lock this already is: this
            // keeps it shared and never waits.
            if let Err(err) = flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) {
                return Err(WebError::Integrity(format!(
                    "--staging-lock-fd {fd} does not hold the staging lock: {err}"
                )));
            }
        }
        if ADOPTED.swap(true, Ordering::AcqRel) {
            return Err(WebError::Integrity(
                "a staging lock descriptor was already adopted".into(),
            ));
        }
        // SAFETY: the descriptor is open (checked above), was inherited for this process alone,
        // and the `ADOPTED` flag guarantees no second owner is ever made from a number.
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: `fd` is open and owned by `owned`; this sets only its close-on-exec flag.
        if unsafe { libc::fcntl(owned.as_raw_fd(), libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(Self { _fd: owned })
    }
}

#[cfg(test)]
#[path = "host_staging_tests.rs"]
mod tests;
