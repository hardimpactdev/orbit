//! Reclaims what Antigravity instances leave on disk: the slots of deleted and expired threads,
//! stale generated files of quiet ones, old copies in the legacy shared folder, and old logs.
//!
//! What may go is the engine's decision alone ([`RetentionEvidence`]); a thread, slot or
//! conversation the evidence does not name is unknown and stays. Everything here is retried by
//! the next sweep, so a busy slot or a failed removal is only counted. Links are never followed.
//! Messages name no path, file content or conversation.
//!
//! Everything here blocks: call it off the runtime thread.

use std::collections::{HashMap, HashSet};
use std::io::ErrorKind::{NotFound, WouldBlock};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use conn_provider::{RetentionEvidence, RetentionState, ThreadRetention};
use rusqlite::{Connection, OpenFlags};

use crate::antigravity;
use crate::antigravity_slot::{self, CleanupLock, LEGACY, children, safe_id};
use crate::antigravity_work::{database, managed_dir};

/// The logs kept in `antigravity-acp/log` besides those of running processes, newest first.
/// Older than the retention window they go too.
const MAX_LOGS: usize = 64;
/// Slots held at once while the evidence is read again. A spawn waits for its slot for 10 s.
const SLOT_BATCH: usize = 8;
/// What agy writes for itself below `brain/<id>/.system_generated`. It resumes from the
/// conversation database, not from these.
const GENERATED: [&str; 3] = ["logs", "steps", "tasks"];
/// A conversation's files. The database goes last, so an interrupted removal is found again.
const CONVERSATION_FILES: [&str; 5] = [".meta", ".db-wal", ".db-shm", ".db-journal", ".db"];

/// What one sweep did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AntigravitySweep {
    pub slots_removed: usize,
    pub generated_files_removed: usize,
    pub legacy_conversations_removed: usize,
    pub logs_removed: usize,
    pub bytes_freed: u64,
    /// Slots a process still uses; the next sweep tries again.
    pub busy: usize,
    /// Removals and reads that failed; the next sweep tries again.
    pub failed: usize,
}

/// Empties the slot of a deleted thread in every instance it ran under. An error (a process
/// still uses the slot, or a removal failed) means: try again.
pub fn remove_thread_slots(state_dir: &Path, thread_id: &str) -> Result<(), String> {
    let mut error = None;
    for profile in profiles(state_dir).map_err(|e| failure(&e))? {
        let emptied = CleanupLock::acquire(&profile, thread_id)
            .and_then(|slot| slot.map_or(Ok(()), |slot| slot.empty()));
        if let Err(e) = emptied {
            error = Some(failure(&e));
        }
    }
    error.map_or(Ok(()), Err)
}

fn failure(error: &std::io::Error) -> String {
    if error.kind() == WouldBlock {
        "an Antigravity process still uses the thread's folder".to_owned()
    } else {
        format!("removing the thread's Antigravity folder: {}", error.kind())
    }
}

/// One sweep over every instance's profile. `evidence` reads the current evidence: once to find
/// what may go, and again while the slots to change are held, so a thread that came back in
/// between keeps its slot.
pub fn sweep_antigravity(
    state_dir: &Path,
    evidence: &dyn Fn() -> Result<Option<RetentionEvidence>, String>,
) -> Result<AntigravitySweep, String> {
    let mut report = AntigravitySweep::default();
    let Some(first) = evidence()? else {
        return Ok(report);
    };
    let known = Known::new(&first);
    for profile in profiles(state_dir).map_err(|e| failure(&e))? {
        sweep_slots(&profile, &known, evidence, &mut report)?;
        if sweep_legacy(&profile, &known, &mut report).is_err() {
            report.failed += 1;
        }
        if sweep_logs(&profile, known.cutoff, &mut report).is_err() {
            report.failed += 1;
        }
    }
    Ok(report)
}

/// The instances' profile folders, also of instances the settings no longer have.
fn profiles(state_dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let Some(root) = managed_dir(state_dir, &["providers", antigravity::DRIVER]) else {
        return Ok(Vec::new());
    };
    let mut found = Vec::new();
    for entry in std::fs::read_dir(&root)? {
        let name = entry?.file_name();
        if let Some(name) = name.to_str()
            && name.len() == 64
            && name.bytes().all(|b| b.is_ascii_hexdigit())
            && let Some(dir) = managed_dir(&root, &[name])
        {
            found.push(dir);
        }
    }
    Ok(found)
}

/// The evidence, by the names the files have.
struct Known<'a> {
    cutoff: SystemTime,
    /// By slot folder name.
    slots: HashMap<String, &'a ThreadRetention>,
    /// The threads that name a conversation, by profile folder name and native id.
    claims: HashMap<(String, &'a str), Vec<&'a ThreadRetention>>,
}

impl<'a> Known<'a> {
    fn new(evidence: &'a RetentionEvidence) -> Self {
        let mut slots = HashMap::new();
        let mut claims: HashMap<_, Vec<&ThreadRetention>> = HashMap::new();
        for thread in &evidence.threads {
            slots.insert(antigravity_slot::slot_key(&thread.thread_id), thread);
            for used in &thread.conversations {
                let profile = antigravity::profile_key(&used.provider_instance_id);
                claims
                    .entry((profile, used.native_id.as_str()))
                    .or_default()
                    .push(thread);
            }
        }
        Self {
            cutoff: time(evidence.cutoff_ms),
            slots,
            claims,
        }
    }

    fn claims(&self, profile: &Path, id: &'a str) -> &[&'a ThreadRetention] {
        let name = profile.file_name().and_then(|n| n.to_str()).unwrap_or("");
        self.claims
            .get(&(name.to_owned(), id))
            .map_or(&[], Vec::as_slice)
    }

    /// The threads that own `family`: `None` when that is not certain (nothing names one of its
    /// top conversations) or one of them is protected.
    fn owners(
        &self,
        profile: &Path,
        family: &'a Family,
    ) -> Option<Vec<(&'a str, &'a ThreadRetention)>> {
        if family.linked || family.tops.is_empty() {
            return None;
        }
        if family
            .tops
            .iter()
            .any(|id| self.claims(profile, id).is_empty())
        {
            return None;
        }
        let owners: Vec<_> = family
            .members
            .iter()
            .flat_map(|id| {
                let claims = self.claims(profile, id);
                claims.iter().map(move |thread| (id.as_str(), *thread))
            })
            .collect();
        owners
            .iter()
            .all(|(_, thread)| thread.state != RetentionState::Protected)
            .then_some(owners)
    }
}

fn time(ms: i64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(u64::try_from(ms).unwrap_or(0))
}

// ---- slots --------------------------------------------------------------------------------

fn sweep_slots(
    profile: &Path,
    known: &Known<'_>,
    evidence: &dyn Fn() -> Result<Option<RetentionEvidence>, String>,
    report: &mut AntigravitySweep,
) -> Result<(), String> {
    let Some(root) = managed_dir(profile, &["threads"]) else {
        return Ok(());
    };
    let Ok(entries) = std::fs::read_dir(&root) else {
        report.failed += 1;
        return Ok(());
    };
    let mut candidates = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(thread) = name.to_str().and_then(|name| known.slots.get(name)) else {
            continue;
        };
        let Some(dir) = managed_dir(&root, &[name.to_str().unwrap_or("")]) else {
            continue;
        };
        let work = match thread.state {
            RetentionState::Protected => Ok(false),
            RetentionState::Quiet => {
                stale_generated(profile, &dir, thread, known).map(|files| !files.is_empty())
            }
            RetentionState::Expired | RetentionState::Deleted => antigravity_slot::holds_data(&dir),
        };
        match work {
            Ok(true) => candidates.push(*thread),
            Ok(false) => {}
            Err(_) => report.failed += 1,
        }
    }
    for batch in candidates.chunks(SLOT_BATCH) {
        let mut held = Vec::new();
        for thread in batch {
            match CleanupLock::acquire(profile, &thread.thread_id) {
                Ok(Some(slot)) => held.push((*thread, slot)),
                Ok(None) => {}
                Err(e) if e.kind() == WouldBlock => report.busy += 1,
                Err(_) => report.failed += 1,
            }
        }
        if held.is_empty() {
            continue;
        }
        let Some(now) = evidence()? else {
            return Ok(());
        };
        let now = Known::new(&now);
        for (before, slot) in held {
            let key = antigravity_slot::slot_key(&before.thread_id);
            let Some(thread) = now
                .slots
                .get(&key)
                .filter(|now| now.generation == before.generation)
            else {
                continue;
            };
            if clean_slot(profile, &slot, thread, &now, report).is_err() {
                report.failed += 1;
            }
        }
    }
    Ok(())
}

fn clean_slot(
    profile: &Path,
    slot: &CleanupLock,
    thread: &ThreadRetention,
    known: &Known<'_>,
    report: &mut AntigravitySweep,
) -> std::io::Result<()> {
    match thread.state {
        RetentionState::Protected => {}
        RetentionState::Quiet => {
            for file in stale_generated(profile, slot.dir(), thread, known)? {
                let bytes = file.symlink_metadata()?.len();
                std::fs::remove_file(&file)?;
                report.generated_files_removed += 1;
                report.bytes_freed += bytes;
            }
        }
        RetentionState::Expired | RetentionState::Deleted => {
            // A conversation written after the pruning is not the one that expired.
            if thread.state == RetentionState::Expired {
                let Some(pruned) = thread.pruned_at_ms.map(time) else {
                    return Ok(());
                };
                if measure(&slot.dir().join("conversations"))?.newest > pruned {
                    return Ok(());
                }
            }
            let bytes = measure(slot.dir())?.bytes;
            slot.empty()?;
            report.slots_removed += 1;
            report.bytes_freed += bytes;
        }
    }
    Ok(())
}

/// The generated files in a quiet thread's slot from before the retention window, in the
/// conversations that are certainly its own.
fn stale_generated(
    profile: &Path,
    slot: &Path,
    thread: &ThreadRetention,
    known: &Known<'_>,
) -> std::io::Result<Vec<PathBuf>> {
    let mut stale = Vec::new();
    for family in families(slot)? {
        let owned = known
            .owners(profile, &family)
            .is_some_and(|owners| owners.iter().any(|(_, t)| t.thread_id == thread.thread_id));
        if !owned {
            continue;
        }
        for id in &family.members {
            for folder in GENERATED {
                let parts = ["brain", id, ".system_generated", folder];
                if let Some(dir) = managed_dir(slot, &parts) {
                    files_in(&dir, &mut |path, meta| {
                        if meta.modified()? < known.cutoff {
                            stale.push(path);
                        }
                        Ok(())
                    })?;
                }
            }
        }
    }
    Ok(stale)
}

// ---- the legacy shared folder -------------------------------------------------------------

/// Removes a legacy conversation with its subagents' conversations and brains once every thread
/// that names one of them is gone, or is quiet and has a complete copy in its slot.
fn sweep_legacy(
    profile: &Path,
    known: &Known<'_>,
    report: &mut AntigravitySweep,
) -> std::io::Result<()> {
    let Some(legacy) = managed_dir(profile, &[LEGACY]) else {
        return Ok(());
    };
    for family in families(&legacy)? {
        let Some(owners) = known.owners(profile, &family) else {
            continue;
        };
        match remove_family(profile, &legacy, &family, &owners, known.cutoff) {
            Ok(None) => {}
            Ok(Some(bytes)) => {
                report.legacy_conversations_removed += family.members.len();
                report.bytes_freed += bytes;
            }
            Err(e) if e.kind() == WouldBlock => report.busy += 1,
            Err(_) => report.failed += 1,
        }
    }
    Ok(())
}

/// The bytes freed; `None` when the family has to stay.
fn remove_family(
    profile: &Path,
    legacy: &Path,
    family: &Family,
    owners: &[(&str, &ThreadRetention)],
    cutoff: SystemTime,
) -> std::io::Result<Option<u64>> {
    let mut size = Size::default();
    for id in &family.members {
        for path in paths_of(legacy, id) {
            size.add(measure(&path)?);
        }
    }
    if size.newest >= cutoff {
        return Ok(None);
    }
    // Held until the removal is over, so no agy starts in a slot whose copy is relied on.
    let mut slots: HashMap<&str, CleanupLock> = HashMap::new();
    for (id, thread) in owners {
        if thread.state.is_gone() {
            continue;
        }
        if !slots.contains_key(thread.thread_id.as_str()) {
            let Some(slot) = CleanupLock::acquire(profile, &thread.thread_id)? else {
                return Ok(None);
            };
            slots.insert(&thread.thread_id, slot);
        }
        let Some(slot) = slots.get(thread.thread_id.as_str()) else {
            return Ok(None);
        };
        for id in family.below(id) {
            if !is_copied(legacy, slot.dir(), id)? {
                return Ok(None);
            }
        }
    }
    let mut unused = Vec::new();
    for id in &family.members {
        let db = legacy.join("conversations").join(format!("{id}.db"));
        if db.symlink_metadata().is_ok() {
            let Some(lock) = lock_database(&db) else {
                return Err(WouldBlock.into());
            };
            unused.push(lock);
        }
    }
    // Subagents first: until its own brain goes, a conversation still names them.
    for id in family.members.iter().rev() {
        for path in paths_of(legacy, id) {
            let removed = match path.symlink_metadata() {
                Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(&path),
                Ok(_) => std::fs::remove_file(&path),
                Err(e) => Err(e),
            };
            if let Err(e) = removed
                && e.kind() != NotFound
            {
                return Err(e);
            }
        }
    }
    drop(unused);
    Ok(Some(size.bytes))
}

/// A conversation's brain and files in an app-data folder, in the order they are removed.
fn paths_of(app_data: &Path, id: &str) -> Vec<PathBuf> {
    let conversations = app_data.join("conversations");
    std::iter::once(app_data.join("brain").join(id))
        .chain(CONVERSATION_FILES.map(|suffix| conversations.join(format!("{id}{suffix}"))))
        .collect()
}

/// The database, locked against every other connection; `None` while one has it open, and for
/// a file that is no database.
fn lock_database(path: &Path) -> Option<Connection> {
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .ok()?;
    db.busy_timeout(Duration::ZERO).ok()?;
    db.execute_batch("PRAGMA locking_mode = EXCLUSIVE; BEGIN EXCLUSIVE;")
        .ok()?;
    Some(db)
}

/// Whether the slot has all of the legacy conversation: a sound database with every one of its
/// steps, and its files. The slot's copy may have gone on since, and its generated files may
/// have been pruned.
fn is_copied(legacy: &Path, slot: &Path, id: &str) -> std::io::Result<bool> {
    let meta = format!("{id}.meta");
    if legacy.join("conversations").join(&meta).exists()
        && !is_file(&slot.join("conversations").join(&meta))
    {
        return Ok(false);
    }
    if let Some(brain) = managed_dir(legacy, &["brain", id]) {
        let generated = GENERATED.map(|name| brain.join(".system_generated").join(name));
        let mut missing = false;
        files_in(&brain, &mut |path, _| {
            if !generated.iter().any(|dir| path.starts_with(dir))
                && let Ok(inside) = path.strip_prefix(legacy)
            {
                missing |= !is_file(&slot.join(inside));
            }
            Ok(())
        })?;
        if missing {
            return Ok(false);
        }
    }
    Ok(has_all_steps(legacy, slot, id).unwrap_or(false))
}

fn is_file(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|m| m.is_file())
}

fn has_all_steps(legacy: &Path, slot: &Path, id: &str) -> Option<bool> {
    let steps = |db: &Connection| -> rusqlite::Result<HashSet<(i64, i64)>> {
        db.prepare("SELECT idx, step_type FROM steps")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect()
    };
    let (old, copy) = (database(legacy, id)?, database(slot, id)?);
    if !steps(&old).ok()?.is_subset(&steps(&copy).ok()?) {
        return Some(false);
    }
    let check: String = copy
        .query_row("PRAGMA quick_check(1)", [], |row| row.get(0))
        .ok()?;
    Some(check == "ok")
}

// ---- conversations and their subagents ----------------------------------------------------

/// Conversations of one app-data folder that belong together: each is a subagent of another
/// one here, or has one.
struct Family {
    /// Every conversation before its subagents.
    members: Vec<String>,
    /// Those that are no subagent of another one here.
    tops: Vec<String>,
    subagents: HashMap<String, Vec<String>>,
    /// Something in it is a link, so where it is stored is not certain.
    linked: bool,
}

impl Family {
    /// `id` and every conversation below it.
    fn below<'s>(&'s self, id: &'s str) -> Vec<&'s str> {
        let mut found = vec![id];
        let mut next = 0;
        while let Some(id) = found.get(next).copied() {
            for child in self.subagents.get(id).into_iter().flatten() {
                if !found.contains(&child.as_str()) {
                    found.push(child);
                }
            }
            next += 1;
        }
        found
    }
}

/// The conversations and brains of an app-data folder. A folder that is a link holds none; one
/// that cannot be read is an error, never "no subagents".
fn families(app_data: &Path) -> std::io::Result<Vec<Family>> {
    // Each id, and whether one of its files is a link (or anything else it should not be).
    let mut linked: HashMap<String, bool> = HashMap::new();
    if let Some(dir) = managed_dir(app_data, &["conversations"]) {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let id = name.to_str().and_then(|name| {
                CONVERSATION_FILES
                    .iter()
                    .find_map(|suffix| name.strip_suffix(suffix))
            });
            if let Some(id) = id.filter(|id| safe_id(id)) {
                *linked.entry(id.to_owned()).or_default() |= !entry.file_type()?.is_file();
            }
        }
    }
    let mut subagents: HashMap<String, Vec<String>> = HashMap::new();
    if let Some(dir) = managed_dir(app_data, &["brain"]) {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(id) = name.to_str().filter(|id| safe_id(id)) else {
                continue;
            };
            let is_dir = entry.file_type()?.is_dir();
            *linked.entry(id.to_owned()).or_default() |= !is_dir;
            if is_dir {
                subagents.insert(id.to_owned(), children(&entry.path())?);
            }
        }
    }
    let mut parents: HashMap<String, Vec<String>> = HashMap::new();
    for (id, below) in &mut subagents {
        below.retain(|child| child != id && linked.contains_key(child));
        for child in below {
            parents.entry(child.clone()).or_default().push(id.clone());
        }
    }

    let mut ids: Vec<&String> = linked.keys().collect();
    ids.sort_unstable();
    let mut seen: HashSet<&str> = HashSet::new();
    let mut out = Vec::new();
    for id in ids {
        if !seen.insert(id) {
            continue;
        }
        let mut together = vec![id.as_str()];
        let mut next = 0;
        while let Some(id) = together.get(next).copied() {
            let near = [subagents.get(id), parents.get(id)];
            for other in near.into_iter().flatten().flatten() {
                if seen.insert(other) {
                    together.push(other);
                }
            }
            next += 1;
        }
        let tops: Vec<String> = together
            .iter()
            .filter(|id| !parents.contains_key(**id))
            .map(|id| (*id).to_owned())
            .collect();
        let mut family = Family {
            members: Vec::new(),
            tops,
            subagents: together
                .iter()
                .filter_map(|id| Some(((*id).to_owned(), subagents.get(*id)?.clone())))
                .collect(),
            linked: together
                .iter()
                .any(|id| linked.get(*id).copied().unwrap_or(true)),
        };
        family.members = parents_first(&family, &parents);
        // Conversations that only name each other have no top: nothing tells whose they are.
        if family.members.len() == together.len() {
            out.push(family);
        }
    }
    Ok(out)
}

/// A family's conversations, each after all that name it as a subagent. One in a circle of
/// names is left out.
fn parents_first(family: &Family, parents: &HashMap<String, Vec<String>>) -> Vec<String> {
    let mut waiting: HashMap<&str, usize> = parents
        .iter()
        .map(|(id, p)| (id.as_str(), p.len()))
        .collect();
    let mut ordered = family.tops.clone();
    let mut next = 0;
    while let Some(id) = ordered.get(next).cloned() {
        for child in family.subagents.get(&id).into_iter().flatten() {
            if let Some(left) = waiting.get_mut(child.as_str()) {
                *left = left.saturating_sub(1);
                if *left == 0 {
                    ordered.push(child.clone());
                }
            }
        }
        next += 1;
    }
    ordered
}

// ---- logs ---------------------------------------------------------------------------------

/// Bounds `antigravity-acp/log` by age and count. A log is named after its process, not after
/// a conversation, so those of running processes are told by name and stay.
fn sweep_logs(
    profile: &Path,
    cutoff: SystemTime,
    report: &mut AntigravitySweep,
) -> std::io::Result<()> {
    let Some(dir) = managed_dir(profile, &[LEGACY, "log"]) else {
        return Ok(());
    };
    let mut logs = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        if meta.is_file() && !antigravity::LiveLog::is_live(&entry.file_name()) {
            logs.push((meta.modified()?, meta.len(), entry.path()));
        }
    }
    logs.sort_unstable_by(|a, b| b.cmp(a));
    for (n, (modified, bytes, path)) in logs.into_iter().enumerate() {
        if n < MAX_LOGS && modified >= cutoff {
            continue;
        }
        match std::fs::remove_file(path) {
            Ok(()) => {
                report.logs_removed += 1;
                report.bytes_freed += bytes;
            }
            Err(e) if e.kind() == NotFound => {}
            Err(_) => report.failed += 1,
        }
    }
    Ok(())
}

// ---- walking ------------------------------------------------------------------------------

/// Every regular file below the folder `dir`. Links are not followed and not reported.
fn files_in(
    dir: &Path,
    each: &mut dyn FnMut(PathBuf, std::fs::Metadata) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let mut folders = vec![dir.to_owned()];
    while let Some(dir) = folders.pop() {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            // Of the entry itself, not of what a link names.
            let meta = entry.metadata()?;
            if meta.is_dir() {
                folders.push(entry.path());
            } else if meta.is_file() {
                each(entry.path(), meta)?;
            }
        }
    }
    Ok(())
}

struct Size {
    bytes: u64,
    /// When the newest file was written. Reading a database makes an index (`-shm`) and an empty
    /// log for it, so those do not count.
    newest: SystemTime,
}

impl Default for Size {
    fn default() -> Self {
        Self {
            bytes: 0,
            newest: UNIX_EPOCH,
        }
    }
}

impl Size {
    fn add(&mut self, other: Self) {
        self.bytes += other.bytes;
        self.newest = self.newest.max(other.newest);
    }
}

/// The regular files at or below `path`; nothing when it is absent.
fn measure(path: &Path) -> std::io::Result<Size> {
    let mut size = Size::default();
    let mut add = |path: PathBuf, meta: std::fs::Metadata| {
        size.bytes += meta.len();
        if meta.len() > 0 && path.extension().is_none_or(|e| e != "db-shm") {
            size.newest = size.newest.max(meta.modified()?);
        }
        Ok(())
    };
    match path.symlink_metadata() {
        Ok(meta) if meta.is_dir() => files_in(path, &mut add)?,
        Ok(meta) if meta.is_file() => add(path.to_owned(), meta)?,
        Ok(_) => {}
        Err(e) if e.kind() == NotFound => {}
        Err(e) => return Err(e),
    }
    Ok(size)
}

#[cfg(test)]
#[path = "antigravity_sweep_tests.rs"]
mod tests;
