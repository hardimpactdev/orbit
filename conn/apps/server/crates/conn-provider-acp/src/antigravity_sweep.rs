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
use std::io::BufRead;
use std::io::ErrorKind::{NotFound, WouldBlock};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use conn_provider::{RetentionEvidence, RetentionState, ThreadRetention};
use rusqlite::{Connection, OpenFlags, params};

use crate::antigravity;
use crate::antigravity_slot::{self, CleanupLock, LEGACY, children, safe_id, subagent_list};
use crate::antigravity_work::{database, managed_dir, managed_file, read_managed_child_json};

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
        if sweep_logs(&profile, known.cutoff, &mut report).is_err() {
            report.failed += 1;
        }
        sweep_slots(&profile, &known, evidence, &mut report)?;
        sweep_legacy(&profile, &known, evidence, &mut report)?;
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
    /// The threads that name a conversation, by profile folder name, then native id.
    claims: HashMap<String, HashMap<&'a str, Vec<&'a ThreadRetention>>>,
}

impl<'a> Known<'a> {
    fn new(evidence: &'a RetentionEvidence) -> Self {
        let mut slots = HashMap::new();
        let mut claims: HashMap<_, HashMap<_, Vec<&ThreadRetention>>> = HashMap::new();
        for thread in &evidence.threads {
            slots.insert(antigravity_slot::slot_key(&thread.thread_id), thread);
            for used in &thread.conversations {
                let profile = antigravity::profile_key(&used.provider_instance_id);
                claims
                    .entry(profile)
                    .or_default()
                    .entry(used.native_id.as_str())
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

    /// The threads that own `family`, each once: `None` when that is not certain (nothing names
    /// one of its top conversations, or two threads name the same one) or one is protected.
    fn owners(&self, profile: &Path, family: &Family) -> Option<Vec<&'a ThreadRetention>> {
        let claims = self.claims.get(profile.file_name()?.to_str()?)?;
        let named = |id: &String| claims.contains_key(id.as_str());
        if family.uncertain || !family.tops.iter().all(named) {
            return None;
        }
        let mut owners: Vec<&ThreadRetention> = Vec::new();
        for id in &family.members {
            match claims.get(id.as_str()).map(Vec::as_slice) {
                None => {}
                Some([thread]) if thread.state != RetentionState::Protected => {
                    if !owners.iter().any(|o| o.thread_id == thread.thread_id) {
                        owners.push(thread);
                    }
                }
                Some(_) => return None,
            }
        }
        (!owners.is_empty()).then_some(owners)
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
/// conversations that no other thread names, nor any of their subagents.
fn stale_generated(
    profile: &Path,
    slot: &Path,
    thread: &ThreadRetention,
    known: &Known<'_>,
) -> std::io::Result<Vec<PathBuf>> {
    let mut stale = Vec::new();
    for family in families(slot)? {
        let owners = known.owners(profile, &family).unwrap_or_default();
        if !matches!(owners.as_slice(), [only] if only.thread_id == thread.thread_id) {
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
/// that names one of them is gone, or its one owner is quiet and has a complete copy in its
/// slot. The owners' slots are held and the evidence is read again before anything goes.
fn sweep_legacy(
    profile: &Path,
    known: &Known<'_>,
    evidence: &dyn Fn() -> Result<Option<RetentionEvidence>, String>,
    report: &mut AntigravitySweep,
) -> Result<(), String> {
    let Some(legacy) = managed_dir(profile, &[LEGACY]) else {
        return Ok(());
    };
    let Ok(families) = families(&legacy) else {
        report.failed += 1;
        return Ok(());
    };
    for family in families {
        let Some(owners) = known.owners(profile, &family) else {
            continue;
        };
        match may_go(profile, &legacy, &family, &owners, known.cutoff) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(_) => {
                report.failed += 1;
                continue;
            }
        }
        let held = match hold_owners(profile, &owners) {
            Ok(Some(held)) => held,
            Ok(None) => continue,
            Err(e) if e.kind() == WouldBlock => {
                report.busy += 1;
                continue;
            }
            Err(_) => {
                report.failed += 1;
                continue;
            }
        };
        let Some(now) = evidence()? else {
            return Ok(());
        };
        let now = Known::new(&now);
        let same = |now: &[&ThreadRetention]| {
            now.len() == owners.len()
                && now.iter().zip(&owners).all(|(now, before)| {
                    now.thread_id == before.thread_id && now.generation == before.generation
                })
        };
        let Some(owners) = now.owners(profile, &family).filter(|now| same(now)) else {
            continue;
        };
        let removed = may_go(profile, &legacy, &family, &owners, now.cutoff)
            .and_then(|go| go.then(|| remove_family(&legacy, &family)).transpose());
        match removed {
            Ok(None) => {}
            Ok(Some(bytes)) => {
                report.legacy_conversations_removed += family.members.len();
                report.bytes_freed += bytes;
            }
            Err(e) if e.kind() == WouldBlock => report.busy += 1,
            Err(_) => report.failed += 1,
        }
        drop(held);
    }
    Ok(())
}

/// Whether a legacy family is older than the window, and expired or completely copied.
fn may_go(
    profile: &Path,
    legacy: &Path,
    family: &Family,
    owners: &[&ThreadRetention],
    cutoff: SystemTime,
) -> std::io::Result<bool> {
    for id in &family.members {
        for path in paths_of(legacy, id) {
            if measure(&path)?.newest >= cutoff {
                return Ok(false);
            }
        }
    }
    if owners.iter().all(|thread| thread.state.is_gone()) {
        return Ok(true);
    }
    let [owner] = owners else {
        return Ok(false);
    };
    let key = antigravity_slot::slot_key(&owner.thread_id);
    let Some(slot) = managed_dir(profile, &["threads", &key]) else {
        return Ok(false);
    };
    for id in &family.members {
        if !is_copied(legacy, &slot, id)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Holds every owner's slot. An owner without one has no process here; `None` when something
/// else is in a slot's place. `WouldBlock` while a process holds one.
fn hold_owners(
    profile: &Path,
    owners: &[&ThreadRetention],
) -> std::io::Result<Option<Vec<CleanupLock>>> {
    let mut held = Vec::new();
    for owner in owners {
        if let Some(slot) = CleanupLock::acquire(profile, &owner.thread_id)? {
            held.push(slot);
            continue;
        }
        let threads = profile.join("threads");
        let slot = threads.join(antigravity_slot::slot_key(&owner.thread_id));
        let absent =
            !exists(&threads)? || (managed_dir(profile, &["threads"]).is_some() && !exists(&slot)?);
        if !absent {
            return Ok(None);
        }
    }
    Ok(Some(held))
}

/// Whether anything is at `path`, a link included. An error other than "not found" is no answer.
fn exists(path: &Path) -> std::io::Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Removes a legacy family and returns the bytes freed. `WouldBlock` while something has one of
/// its databases open.
fn remove_family(legacy: &Path, family: &Family) -> std::io::Result<u64> {
    let mut unused = Vec::new();
    let mut bytes = 0;
    for id in &family.members {
        let db = legacy.join("conversations").join(format!("{id}.db"));
        if exists(&db)? {
            unused.push(lock_database(&db).ok_or(WouldBlock)?);
        }
    }
    // Subagents first: until its own brain goes, a conversation still names them.
    for id in family.members.iter().rev() {
        if !real_folders(legacy)? {
            return Err(std::io::Error::other("a conversation folder is a link"));
        }
        for path in paths_of(legacy, id) {
            bytes += measure(&path)?.bytes;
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
    Ok(bytes)
}

/// Whether both folders an app-data folder keeps conversations in are absent or real folders.
/// Below a link, a path leads out of the profile.
fn real_folders(app_data: &Path) -> std::io::Result<bool> {
    for name in ["conversations", "brain"] {
        if exists(&app_data.join(name))? && managed_dir(app_data, &[name]).is_none() {
            return Ok(false);
        }
    }
    Ok(true)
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

/// Whether the slot has all of the legacy conversation, by content: its `.meta` and brain files
/// byte for byte, and every row of its database. The slot's copy may have more. One that has
/// changed what it copied is not told from an incomplete one, so the legacy copy then stays
/// until its thread expires.
fn is_copied(legacy: &Path, slot: &Path, id: &str) -> std::io::Result<bool> {
    let meta = format!("{id}.meta");
    if exists(&legacy.join("conversations").join(&meta))?
        && !same_file(legacy, slot, &["conversations", &meta])?
    {
        return Ok(false);
    }
    let brain = legacy.join("brain").join(id);
    if exists(&brain)? && !same_brain(legacy, slot, &brain)? {
        return Ok(false);
    }
    // An unreadable database, or one with a layout this cannot compare, is not proven complete.
    Ok(same_rows(legacy, slot, id).unwrap_or(false))
}

fn same_brain(legacy: &Path, slot: &Path, brain: &Path) -> std::io::Result<bool> {
    // Generated files as old as the legacy copy are stale in the slot too, and pruned there.
    let generated = GENERATED.map(|name| brain.join(".system_generated").join(name));
    let mut folders = vec![brain.to_owned()];
    while let Some(dir) = folders.pop() {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let (path, kind) = (entry.path(), entry.file_type()?);
            if generated.contains(&path) && kind.is_dir() {
                continue;
            }
            if kind.is_dir() {
                folders.push(path);
                continue;
            }
            // A migration copies no links, and a name that is not text cannot be checked.
            let parts: Option<Vec<&str>> = path
                .strip_prefix(legacy)
                .ok()
                .and_then(|inside| inside.iter().map(|part| part.to_str()).collect());
            match parts {
                Some(parts) if kind.is_file() && same_file(legacy, slot, &parts)? => {}
                _ => return Ok(false),
            }
        }
    }
    Ok(true)
}

/// Whether both folders hold a regular file at `parts`, reached through no link, with the same
/// bytes.
fn same_file(legacy: &Path, slot: &Path, parts: &[&str]) -> std::io::Result<bool> {
    let (Some(old), Some(copy)) = (managed_file(legacy, parts), managed_file(slot, parts)) else {
        return Ok(false);
    };
    let mut old = std::io::BufReader::new(std::fs::File::open(old)?);
    let mut copy = std::io::BufReader::new(std::fs::File::open(copy)?);
    loop {
        let (a, b) = (old.fill_buf()?, copy.fill_buf()?);
        let n = a.len().min(b.len());
        if n == 0 {
            return Ok(a.len() == b.len());
        }
        if a.get(..n) != b.get(..n) {
            return Ok(false);
        }
        old.consume(n);
        copy.consume(n);
    }
}

/// Whether the slot's database is sound and has every table of the legacy one with every row of
/// it unchanged, also those only its write-ahead log holds. `None` when that cannot be told.
fn same_rows(legacy: &Path, slot: &Path, id: &str) -> Option<bool> {
    let old = managed_file(legacy, &["conversations", &format!("{id}.db")])?;
    let db = database(slot, id)?;
    // The connection's flags hold for it too: read only, no links.
    db.execute("ATTACH ?1 AS legacy", [old.to_str()?]).ok()?;
    let tables: Vec<(String, bool)> = db
        .prepare(
            "SELECT o.name, EXISTS(SELECT 1 FROM main.sqlite_schema n
                 WHERE n.type = 'table' AND n.name = o.name AND n.sql = o.sql)
             FROM legacy.sqlite_schema o WHERE o.type = 'table' AND o.name NOT LIKE 'sqlite\\_%' ESCAPE '\\'",
        )
        .ok()?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .ok()?
        .collect::<rusqlite::Result<_>>()
        .ok()?;
    if !tables.iter().any(|(name, _)| name == "steps") {
        return None;
    }
    let quoted = |name: &str| format!("\"{}\"", name.replace('"', "\"\""));
    for (table, known) in tables {
        if !known {
            return Some(false);
        }
        let same: String = db
            .prepare("SELECT name FROM pragma_table_info(?1, 'legacy')")
            .ok()?
            .query_map(params![table], |row| row.get::<_, String>(0))
            .ok()?
            .map(|column| {
                let column = quoted(&column?);
                Ok(format!(" AND n.{column} COLLATE BINARY IS o.{column}"))
            })
            .collect::<rusqlite::Result<_>>()
            .ok()?;
        let table = quoted(&table);
        let differs: bool = db
            .query_row(
                &format!(
                    "SELECT EXISTS(SELECT 1 FROM legacy.{table} o WHERE NOT EXISTS(
                       SELECT 1 FROM main.{table} n WHERE n.rowid = o.rowid{same}))"
                ),
                [],
                |row| row.get(0),
            )
            .ok()?;
        if differs {
            return Some(false);
        }
    }
    let check: String = db
        .query_row("PRAGMA main.quick_check(1)", [], |row| row.get(0))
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
    /// Something in it is a link, or a subagent's entry is not certain, so neither is what
    /// belongs to it.
    uncertain: bool,
}

/// The conversations and brains of an app-data folder. None when either folder is a link. A
/// folder or subagent list that cannot be read, or a list reached through a link, is an error for
/// all of them, never "no subagents": any conversation here may be one it names.
fn families(app_data: &Path) -> std::io::Result<Vec<Family>> {
    if !real_folders(app_data)? {
        return Ok(Vec::new());
    }
    // Each id, and whether one of its files is a link (or anything else it should not be), or
    // it lists a subagent in a way that proves nothing.
    let mut uncertain: HashMap<String, bool> = HashMap::new();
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
                *uncertain.entry(id.to_owned()).or_default() |= !entry.file_type()?.is_file();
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
            *uncertain.entry(id.to_owned()).or_default() |= !is_dir;
            if is_dir {
                let named = children(&entry.path())?;
                if let Some(list) = subagent_list(&entry.path())?
                    && !named.iter().all(|child| is_subagent_entry(&list, child))
                {
                    uncertain.insert(id.to_owned(), true);
                }
                subagents.insert(id.to_owned(), named);
            }
        }
    }
    let mut parents: HashMap<String, Vec<String>> = HashMap::new();
    for (id, below) in &mut subagents {
        below.retain(|child| child != id && uncertain.contains_key(child));
        for child in below {
            parents.entry(child.clone()).or_default().push(id.clone());
        }
    }

    let mut ids: Vec<&String> = uncertain.keys().collect();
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
            uncertain: together
                .iter()
                .any(|id| uncertain.get(*id).copied().unwrap_or(true)),
        };
        family.members = parents_first(&family, &parents);
        // Conversations that only name each other have no top: nothing tells whose they are.
        if family.members.len() == together.len() {
            out.push(family);
        }
    }
    Ok(out)
}

/// Whether a subagent's entry is a real file that describes the conversation it is named after.
fn is_subagent_entry(list: &Path, id: &str) -> bool {
    read_managed_child_json(list, &format!("{id}.json"), None).is_some_and(|entry| {
        entry["conversationId"]
            .as_str()
            .is_none_or(|named| named == id)
    })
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
