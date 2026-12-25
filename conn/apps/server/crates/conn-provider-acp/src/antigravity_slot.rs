//! One `--app-data-dir` folder (a slot) per Conn thread, and a disposable one per throwaway.
//!
//! Every `agy acp` process of an instance used to share `<profile>/antigravity-acp`. agy keeps
//! each conversation there (`conversations/<id>.db`, `brain/<id>`) and, on every boot,
//! resumes the unfinished conversations it finds (`ResumeConversationsFromRestart`). With one
//! shared folder, each new process resumed other threads' conversations: it took their
//! persisted MCP entries and told their live conversations that "all your subagents and
//! background tasks have been stopped due to server restart" (pingdotgg/t3code#43012).
//!
//! A slot holds only its own thread's conversations, so a boot resumes nothing foreign:
//!
//! - Threads: `<profile>/threads/<sha256(thread id)[..24]>`. Throwaways (model refresh, sign-in
//!   check, text generation): `<profile>/disposable/<uuid>`, removed when the process ends.
//! - The account files are shared: each slot links them to `antigravity-acp/`. agy 1.5.27
//!   writes OAuth files atomically (a rename), which replaces the link with a file; the next
//!   reconcile, before a spawn and after an exit, moves the newer file back to the shared
//!   folder and links it again.
//! - `settings.json` is the slot's own copy. Skills and `mcp_config.json` stay in the profile's
//!   `config/` (`--gemini-dir`), shared as before.
//! - `<slot>/.conn.lock` (`flock`) is held for the process's lifetime; under it, the slot's
//!   conversation summaries are cleared before the boot.
//! - A conversation still in the legacy shared folder is copied into the slot on its first
//!   resume, with its brain and its subagents' conversations. The resume only reads the legacy
//!   folder.
//! - A deleted or expired thread's slot is emptied under the same lock ([`CleanupLock`],
//!   `antigravity_sweep`). The lock file stays, so every process and cleanup of a thread
//!   always locks the same file.
//!
//! Everything here blocks: call it off the runtime thread.

use std::fs::File;
use std::io::ErrorKind::NotFound;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The folder all processes shared before slots, and the home of the shared account files.
pub(crate) const LEGACY: &str = "antigravity-acp";
/// The account files every slot links to the shared folder.
const SHARED: &[&str] = &[
    "acp_token.json",
    "antigravity-oauth-token",
    "installation_id",
    "mcp_oauth_tokens.json",
    "plugin_data",
];
/// What agy keeps of the conversations it may resume; cleared before each boot.
const SUMMARIES: &[&str] = &[
    "conversation_summaries.db",
    "conversation_summaries.db-wal",
    "conversation_summaries.db-shm",
    "conversation_summaries.db-journal",
    "jetbox_summaries_proto.pb",
];
const LOCK: &str = ".conn.lock";
/// How long a spawn waits for an earlier process of the same thread to release its slot.
const LOCK_WAIT: Duration = Duration::from_secs(10);
/// A migration copies at most this many subagent conversations (depth and count).
const MAX_CHILD_DEPTH: usize = 4;
const MAX_CONVERSATIONS: usize = 256;
const STAGING: &str = ".conn-migrating-";

/// Where a slot is: `relative` goes to `--app-data-dir` (agy joins it beneath the profile).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SlotPath {
    pub relative: String,
    pub dir: PathBuf,
    pub disposable: bool,
}

/// The folder name of a thread's slot, below `threads/`.
pub(crate) fn slot_key(thread_id: &str) -> String {
    use sha2::Digest;
    let mut hash = conn_support::hex::hex(&sha2::Sha256::digest(thread_id.as_bytes()));
    hash.truncate(24);
    hash
}

/// The slot of one Conn thread.
pub(crate) fn thread_slot(profile: &Path, thread_id: &str) -> SlotPath {
    let relative = format!("threads/{}", slot_key(thread_id));
    SlotPath {
        dir: profile.join(&relative),
        relative,
        disposable: false,
    }
}

/// A new slot for one throwaway process.
pub(crate) fn disposable_slot(profile: &Path) -> SlotPath {
    let relative = format!("disposable/{}", conn_support::uuid_v4());
    SlotPath {
        dir: profile.join(&relative),
        relative,
        disposable: true,
    }
}

/// The slot that holds a native conversation: the first thread slot with its database, else
/// the legacy shared folder. For readers that know only the session id.
pub(crate) fn app_data_for_session(profile: &Path, session: &str) -> PathBuf {
    let file = format!("{session}.db");
    if safe_id(session)
        && let Ok(entries) = std::fs::read_dir(profile.join("threads"))
    {
        for entry in entries.flatten() {
            let dir = entry.path();
            if dir
                .join("conversations")
                .join(&file)
                .symlink_metadata()
                .is_ok_and(|m| m.is_file())
            {
                return dir;
            }
        }
    }
    profile.join(LEGACY)
}

/// Takes `file`'s lock, waiting up to `wait`. False when another process still holds it.
pub(crate) fn lock_within(file: &File, wait: Duration) -> std::io::Result<bool> {
    let deadline = Instant::now() + wait;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(true),
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(std::fs::TryLockError::WouldBlock) => return Ok(false),
            Err(std::fs::TryLockError::Error(error)) => return Err(error),
        }
    }
}

/// A slot held for one process: the lock is released, the shared files reconciled and a
/// disposable slot removed by [`Self::release`] (or on drop, without the reconcile).
pub(crate) struct Held {
    path: SlotPath,
    shared: PathBuf,
    lock: Option<File>,
}

impl Held {
    /// Creates the slot (0700), takes its lock (waiting up to [`LOCK_WAIT`]), and prepares it
    /// for a boot: summaries cleared, the shared files linked, `settings.json` copied.
    pub(crate) fn acquire(profile: &Path, path: SlotPath) -> std::io::Result<Self> {
        let shared = profile.join(LEGACY);
        for dir in [path.dir.parent().unwrap_or(profile), path.dir.as_path()] {
            std::fs::create_dir_all(dir)?;
            private(dir)?;
        }
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path.dir.join(LOCK))?;
        if !lock_within(&file, LOCK_WAIT)? {
            return Err(std::io::Error::other(
                "another Antigravity process still uses this thread's folder",
            ));
        }
        let held = Self {
            path,
            shared,
            lock: Some(file),
        };
        for name in SUMMARIES {
            remove_file(&held.path.dir.join(name))?;
        }
        if let Err(error) = reconcile(&held.path.dir, &held.shared) {
            eprintln!("Could not link the shared Antigravity account files: {error}");
        }
        copy_settings(&held.shared, &held.path.dir)?;
        Ok(held)
    }

    #[cfg(test)]
    pub(crate) fn dir(&self) -> &Path {
        &self.path.dir
    }

    /// After the process has ended: the shared files reconciled, the lock released, a
    /// disposable slot removed.
    pub(crate) fn release(mut self) {
        if let Err(error) = reconcile(&self.path.dir, &self.shared) {
            eprintln!("Could not reconcile the shared Antigravity account files: {error}");
        }
        self.finish();
    }

    fn finish(&mut self) {
        if let Some(lock) = self.lock.take() {
            if self.path.disposable {
                let _ = std::fs::remove_dir_all(&self.path.dir);
            }
            // Explicitly unlock the open file description before closing: a sibling thread's
            // child between fork and exec still holds a duplicated FD and would otherwise keep
            // the flock alive until exec closes it.
            let _ = lock.unlock();
            drop(lock);
        }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.finish();
    }
}

/// A thread's slot held for cleanup. Unlike [`Held`] it waits for nothing and prepares nothing
/// for a boot; a process of the thread that starts meanwhile waits for it as for another
/// process.
pub(crate) struct CleanupLock {
    dir: PathBuf,
    lock: File,
}

impl CleanupLock {
    /// `None` when the thread has no slot here, or a link is in its place. `WouldBlock` while a
    /// process holds the slot.
    pub(crate) fn acquire(profile: &Path, thread_id: &str) -> std::io::Result<Option<Self>> {
        let managed = crate::antigravity_work::managed_dir;
        let Some(dir) = managed(profile, &["threads", &slot_key(thread_id)]) else {
            return Ok(None);
        };
        let path = dir.join(LOCK);
        if path.symlink_metadata().is_ok_and(|m| !m.is_file()) {
            return Err(std::io::Error::other("the slot's lock is not a file"));
        }
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(std::io::ErrorKind::WouldBlock.into());
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error),
        }
        Ok(Some(Self { dir, lock }))
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    /// Removes all the slot holds but its lock file and [`is_kept`] account files.
    pub(crate) fn empty(&self) -> std::io::Result<()> {
        for entry in std::fs::read_dir(&self.dir)? {
            let entry = entry?;
            if is_kept(&entry)? {
                continue;
            }
            if entry.file_type()?.is_dir() {
                std::fs::remove_dir_all(entry.path())?;
            } else {
                remove_file(&entry.path())?;
            }
        }
        Ok(())
    }
}

impl Drop for CleanupLock {
    fn drop(&mut self) {
        // As in [`Held::finish`]: a child between fork and exec may hold a duplicate.
        let _ = self.lock.unlock();
    }
}

/// What a cleanup leaves in a slot: the lock file, and an account file agy wrote in place of its
/// link. Which of that file and the shared one counts is for [`reconcile`] to say, around a
/// process; a cleanup neither moves it to the shared folder nor drops it.
fn is_kept(entry: &std::fs::DirEntry) -> std::io::Result<bool> {
    let name = entry.file_name();
    Ok(name == LOCK
        || (SHARED.iter().any(|shared| name == *shared) && !entry.file_type()?.is_symlink()))
}

/// Whether a slot holds anything a cleanup removes.
pub(crate) fn holds_data(slot: &Path) -> std::io::Result<bool> {
    for entry in std::fs::read_dir(slot)? {
        if !is_kept(&entry?)? {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(unix)]
fn private(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn private(_dir: &Path) -> std::io::Result<()> {
    Ok(())
}

fn remove_file(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != NotFound => Err(error),
        _ => Ok(()),
    }
}

/// The slot's own `settings.json`, a copy of the shared one `prepare_profile` writes.
fn copy_settings(shared: &Path, slot: &Path) -> std::io::Result<()> {
    let target = slot.join("settings.json");
    if target.symlink_metadata().is_ok_and(|m| !m.is_file()) {
        return Err(std::io::Error::other(
            "the slot's settings.json is not a file",
        ));
    }
    match std::fs::read(shared.join("settings.json")) {
        Ok(body) => conn_support::fs::write_atomic(&target, &body, 0o600),
        Err(error) if error.kind() == NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Each shared account file is a link to the shared folder. A file agy wrote in place of the
/// link (an atomic rewrite, or the first sign-in in this slot) moves to the shared folder when
/// it is at least as new as the shared one; an older one goes. A folder in place of
/// `plugin_data` moves only when the shared folder has none.
fn reconcile(slot: &Path, shared: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(shared)?;
    for name in SHARED {
        let link = slot.join(name);
        let target = shared.join(name);
        let relative = Path::new("..").join("..").join(LEGACY).join(name);
        match link.symlink_metadata() {
            Ok(meta) if meta.is_symlink() => {
                if std::fs::read_link(&link)? == relative {
                    continue;
                }
                std::fs::remove_file(&link)?;
            }
            Ok(meta) if meta.is_file() => {
                let shared_time = target
                    .symlink_metadata()
                    .ok()
                    .filter(std::fs::Metadata::is_file)
                    .and_then(|m| m.modified().ok());
                let newer = match (meta.modified().ok(), shared_time) {
                    (_, None) => true,
                    (Some(slot_time), Some(shared_time)) => slot_time >= shared_time,
                    (None, Some(_)) => false,
                };
                let target_is_dir = target.symlink_metadata().is_ok_and(|m| m.is_dir());
                if newer && !target_is_dir {
                    std::fs::rename(&link, &target)?;
                } else {
                    std::fs::remove_file(&link)?;
                }
            }
            Ok(meta) if meta.is_dir() => {
                if target.symlink_metadata().is_err() {
                    std::fs::rename(&link, &target)?;
                } else {
                    // Both are folders: agy keeps the slot's own copy.
                    continue;
                }
            }
            Ok(_) => continue,
            Err(error) if error.kind() == NotFound => {}
            Err(error) => return Err(error),
        }
        if target.symlink_metadata().is_ok() {
            symlink(&relative, &link)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(not(unix))]
fn symlink(_target: &Path, _link: &Path) -> std::io::Result<()> {
    Ok(())
}

/// A native id that is safe as one path component.
pub(crate) fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// Before a resume: when the slot lacks the conversation and the legacy shared folder has it,
/// copies its database files, its brain and its subagents' conversations into the slot. Each
/// part is copied under a staging name and then renamed; the `.db` is renamed last, so a
/// conversation counts as migrated only once all of it is there. The legacy folder is only
/// read. True when the root conversation was copied now.
pub(crate) fn migrate(legacy: &Path, slot: &Path, session: &str) -> std::io::Result<bool> {
    let mut budget = MAX_CONVERSATIONS;
    migrate_one(legacy, slot, session, 0, &mut budget)
}

fn migrate_one(
    legacy: &Path,
    slot: &Path,
    id: &str,
    depth: usize,
    budget: &mut usize,
) -> std::io::Result<bool> {
    if !safe_id(id) || *budget == 0 {
        return Ok(false);
    }
    *budget -= 1;
    let conversations = slot.join("conversations");
    let db = format!("{id}.db");
    if conversations.join(&db).symlink_metadata().is_ok() {
        return Ok(false);
    }
    let source = legacy.join("conversations");
    if !kind_of(&source.join(&db))?.is_some_and(|kind| kind.is_file()) {
        return Ok(false);
    }
    std::fs::create_dir_all(&conversations)?;
    let brain = legacy.join("brain").join(id);
    let slot_brain = slot.join("brain");
    if kind_of(&brain)?.is_some_and(|kind| kind.is_dir())
        && slot_brain.join(id).symlink_metadata().is_err()
    {
        std::fs::create_dir_all(&slot_brain)?;
        let staging = slot_brain.join(format!("{STAGING}{id}"));
        let _ = std::fs::remove_dir_all(&staging);
        copy_tree(&brain, &staging)?;
        std::fs::rename(&staging, slot_brain.join(id))?;
    }
    if depth < MAX_CHILD_DEPTH {
        for child in children(&slot_brain.join(id))? {
            let _ = migrate_one(legacy, slot, &child, depth + 1, budget)?;
        }
    }
    let suffixes = [".meta", ".db-wal", ".db-shm", ".db-journal", ".db"];
    let mut staged = Vec::new();
    for suffix in suffixes {
        let from = source.join(format!("{id}{suffix}"));
        match kind_of(&from)? {
            None => continue,
            Some(kind) if kind.is_file() => {}
            // Without this part the copy would not be the conversation.
            Some(_) => return Err(std::io::Error::other("a conversation file is a link")),
        }
        let staging = conversations.join(format!("{STAGING}{id}{suffix}"));
        std::fs::copy(&from, &staging)?;
        staged.push((staging, conversations.join(format!("{id}{suffix}"))));
    }
    for (staging, target) in staged {
        std::fs::rename(staging, target)?;
    }
    Ok(true)
}

/// What is at `path`, a link itself; `None` when nothing is. An error is not "nothing".
fn kind_of(path: &Path) -> std::io::Result<Option<std::fs::FileType>> {
    match path.symlink_metadata() {
        Ok(meta) => Ok(Some(meta.file_type())),
        Err(error) if error.kind() == NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Where a brain lists its subagents' conversations (`<id>.json`); `None` when it has no list.
/// A link on the way is an error: what it leads to is not this brain's list.
pub(crate) fn subagent_list(brain: &Path) -> std::io::Result<Option<PathBuf>> {
    let mut path = brain.to_owned();
    for name in [".system_generated", "subagents"] {
        path.push(name);
        match kind_of(&path)? {
            None => return Ok(None),
            Some(kind) if kind.is_dir() => {}
            Some(_) => return Err(std::io::Error::other("a subagent list is not a folder")),
        }
    }
    Ok(Some(path))
}

/// The subagent conversations a brain names, by the file names in its [`subagent_list`].
pub(crate) fn children(brain: &Path) -> std::io::Result<Vec<String>> {
    let Some(list) = subagent_list(brain)? else {
        return Ok(Vec::new());
    };
    let mut found = Vec::new();
    for entry in std::fs::read_dir(list)? {
        let name = entry?.file_name();
        let id = name.to_str().and_then(|n| n.strip_suffix(".json"));
        if let Some(id) = id.filter(|id| safe_id(id)) {
            found.push(id.to_owned());
        }
    }
    Ok(found)
}

/// Copies a folder tree; links are not followed and not copied.
fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let target = to.join(entry.file_name());
        if kind.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else if kind.is_file() {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("conn-agy-slot-{}", conn_support::uuid_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    fn write(path: &Path, body: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    #[test]
    fn thread_slots_are_stable_and_distinct() {
        let profile = Path::new("/p");
        let a = thread_slot(profile, "thread-a");
        assert_eq!(a, thread_slot(profile, "thread-a"));
        assert_ne!(a.dir, thread_slot(profile, "thread-b").dir);
        assert!(a.relative.starts_with("threads/"));
        assert_eq!(a.relative.len(), "threads/".len() + 24);
        assert_eq!(a.dir, profile.join(&a.relative));
        assert!(!a.disposable);
        let d = disposable_slot(profile);
        assert!(d.disposable && d.relative.starts_with("disposable/"));
        assert_ne!(d.dir, disposable_slot(profile).dir);
    }

    #[test]
    fn acquire_links_shared_files_clears_summaries_and_copies_settings() {
        let profile = folder();
        let shared = profile.join(LEGACY);
        write(&shared.join("acp_token.json"), "token");
        write(&shared.join("installation_id"), "install");
        write(&shared.join("plugin_data/x"), "p");
        write(&shared.join("settings.json"), "{\"a\":1}");
        let path = thread_slot(&profile, "t");
        write(&path.dir.join("conversation_summaries.db"), "s");
        write(&path.dir.join("jetbox_summaries_proto.pb"), "s");
        let held = Held::acquire(&profile, path).unwrap();
        let slot = held.dir().to_path_buf();
        for name in ["acp_token.json", "installation_id", "plugin_data"] {
            assert!(
                slot.join(name).symlink_metadata().unwrap().is_symlink(),
                "{name}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(slot.join("acp_token.json")).unwrap(),
            "token"
        );
        // Absent shared files get no dangling link.
        assert!(
            slot.join("mcp_oauth_tokens.json")
                .symlink_metadata()
                .is_err()
        );
        assert!(!slot.join("conversation_summaries.db").exists());
        assert!(!slot.join("jetbox_summaries_proto.pb").exists());
        let settings = slot.join("settings.json");
        assert!(settings.symlink_metadata().unwrap().is_file());
        assert_eq!(std::fs::read_to_string(settings).unwrap(), "{\"a\":1}");
        held.release();
        assert!(slot.exists(), "a thread slot stays");
        std::fs::remove_dir_all(profile).unwrap();
    }

    #[test]
    fn a_held_slot_is_exclusive_until_released() {
        let profile = folder();
        let held = Held::acquire(&profile, thread_slot(&profile, "t")).unwrap();
        let file = File::options()
            .write(true)
            .open(held.dir().join(LOCK))
            .unwrap();
        assert!(matches!(
            file.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        held.release();
        file.try_lock().unwrap();
        std::fs::remove_dir_all(profile).unwrap();
    }

    #[test]
    fn a_disposable_slot_goes_on_release_and_on_drop() {
        let profile = folder();
        let held = Held::acquire(&profile, disposable_slot(&profile)).unwrap();
        let dir = held.dir().to_path_buf();
        write(&dir.join("conversations/x.db"), "db");
        held.release();
        assert!(!dir.exists());
        let held = Held::acquire(&profile, disposable_slot(&profile)).unwrap();
        let dir = held.dir().to_path_buf();
        drop(held);
        assert!(!dir.exists());
        std::fs::remove_dir_all(profile).unwrap();
    }

    /// agy 1.5.27 rewrites OAuth files with a rename, which replaces the link with a file.
    #[test]
    fn a_replaced_link_moves_back_to_the_shared_folder() {
        let profile = folder();
        let shared = profile.join(LEGACY);
        write(&shared.join("acp_token.json"), "old");
        let held = Held::acquire(&profile, thread_slot(&profile, "t")).unwrap();
        let link = held.dir().join("acp_token.json");
        std::fs::remove_file(&link).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&link, "new").unwrap();
        // A file agy wrote that the shared folder lacks moves there too.
        std::fs::write(held.dir().join("mcp_oauth_tokens.json"), "mcp").unwrap();
        held.release();
        assert_eq!(
            std::fs::read_to_string(shared.join("acp_token.json")).unwrap(),
            "new"
        );
        assert_eq!(
            std::fs::read_to_string(shared.join("mcp_oauth_tokens.json")).unwrap(),
            "mcp"
        );
        let slot = thread_slot(&profile, "t").dir;
        assert!(
            slot.join("acp_token.json")
                .symlink_metadata()
                .unwrap()
                .is_symlink()
        );
        assert!(
            slot.join("mcp_oauth_tokens.json")
                .symlink_metadata()
                .unwrap()
                .is_symlink()
        );

        // A slot file older than the shared one goes; the newer shared token stays.
        std::fs::remove_file(slot.join("acp_token.json")).unwrap();
        std::fs::write(slot.join("acp_token.json"), "stale").unwrap();
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(shared.join("acp_token.json"), "newest").unwrap();
        Held::acquire(&profile, thread_slot(&profile, "t"))
            .unwrap()
            .release();
        assert_eq!(
            std::fs::read_to_string(shared.join("acp_token.json")).unwrap(),
            "newest"
        );
        assert_eq!(
            std::fs::read_to_string(slot.join("acp_token.json")).unwrap(),
            "newest"
        );
        std::fs::remove_dir_all(profile).unwrap();
    }

    #[test]
    fn migration_copies_a_conversation_with_its_brain_and_children() {
        let profile = folder();
        let legacy = profile.join(LEGACY);
        for (id, body) in [("root", "r"), ("child", "c"), ("other", "o")] {
            write(&legacy.join(format!("conversations/{id}.db")), body);
            write(&legacy.join(format!("conversations/{id}.db-wal")), "wal");
            write(&legacy.join(format!("brain/{id}/notes.md")), body);
        }
        write(
            &legacy.join("brain/root/.system_generated/subagents/child.json"),
            "{}",
        );
        let slot = thread_slot(&profile, "t").dir;
        std::fs::create_dir_all(&slot).unwrap();
        assert!(migrate(&legacy, &slot, "root").unwrap());
        for id in ["root", "child"] {
            assert!(
                slot.join(format!("conversations/{id}.db")).is_file(),
                "{id}"
            );
            assert!(
                slot.join(format!("conversations/{id}.db-wal")).is_file(),
                "{id}"
            );
            assert!(slot.join(format!("brain/{id}/notes.md")).is_file(), "{id}");
        }
        assert!(!slot.join("conversations/other.db").exists());
        assert!(
            std::fs::read_dir(slot.join("conversations"))
                .unwrap()
                .flatten()
                .all(|e| !e.file_name().to_string_lossy().starts_with(STAGING))
        );
        // The legacy folder is untouched.
        assert!(legacy.join("conversations/root.db").is_file());
        assert!(legacy.join("brain/root/notes.md").is_file());
        // A slot that already has the conversation keeps its own copy.
        std::fs::write(slot.join("conversations/root.db"), "slot").unwrap();
        assert!(!migrate(&legacy, &slot, "root").unwrap());
        assert_eq!(
            std::fs::read_to_string(slot.join("conversations/root.db")).unwrap(),
            "slot"
        );
        // Unsafe ids and absent conversations copy nothing.
        assert!(!migrate(&legacy, &slot, "../root").unwrap());
        assert!(!migrate(&legacy, &slot, "missing").unwrap());
        assert!(!slot.join("conversations/missing.db").exists());
        assert_eq!(app_data_for_session(&profile, "root"), slot);
        assert_eq!(app_data_for_session(&profile, "other"), legacy);
        std::fs::remove_dir_all(profile).unwrap();
    }

    #[test]
    fn release_unlocks_immediately_even_while_a_duplicated_fd_remains_open() {
        let profile = folder();
        let slot = thread_slot(&profile, "t");
        let held = Held::acquire(&profile, slot.clone()).unwrap();
        // Simulate a sibling thread's child between fork and exec holding a duplicated FD
        // to the same open file description.
        let duplicated = held.lock.as_ref().unwrap().try_clone().unwrap();
        let contender = File::options()
            .write(true)
            .open(slot.dir.join(LOCK))
            .unwrap();
        assert!(matches!(
            contender.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        held.release();
        contender.try_lock().unwrap();
        drop(contender);
        drop(duplicated);
        std::fs::remove_dir_all(profile).unwrap();
    }
}
