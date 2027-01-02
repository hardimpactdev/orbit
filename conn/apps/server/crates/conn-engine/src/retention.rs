//! 14-day tiered retention sweeper and streaming v2→v3 storage compactor (`M2.6`).
//!
//! Enforces two clean retention rules controlled by `CONN_RETENTION_DAYS` (default `14`,
//! `0` disables automatic pruning) without ever touching provider JSONL files on disk:
//!
//! 1. **Cold tool-output expiry (all threads, even active long-lived ones):** unlinks daily
//!    `cold/YYYY-MM-DD.pack` files older than `retention_days` (and enforces `CONN_COLD_MAX_BYTES`),
//!    deleting matching `cold_output_refs` rows in SQLite. Hot turns stay immutable; clicking an
//!    expired tool call gracefully shows the inline preview with `outputExpired: true`.
//! 2. **Settled-thread stubbing (`> retention_days`):** evaluates eligibility at the lineage root,
//!    protecting active/running/waiting threads, pinned records (`pinnedAt`), `active_draft`, every
//!    thread the legacy store's rule keeps (`store::expiring_threads`: open runs, held queues,
//!    unsettled effects, lineage), and any lineage ancestor of a retained thread
//!    (`lineage.parentThreadId`, `lineage.rootThreadId`, `forkedFrom.threadId`,
//!    `delegatedFrom.threadId`). A legacy store that cannot be read defers stubbing. Transitions eligible threads atomically to ~500-byte durable stubs
//!    (bumping `generation`, preserving `next_turn_idx` and receipts), deletes heavy content rows,
//!    and runs bounded `PRAGMA incremental_vacuum(256)`.
//!
//! [`retention_evidence`] tells the providers that keep files per thread what these rules made of
//! each thread, so none of them decides an expiry itself.
//!
//! Also provides [`compact_v2_storage`] for offline/restart one-shot compaction of legacy multi-GiB
//! `engine.sqlite` files into compact `engine.sqlite` + `turns-v3.sqlite` + `cold/*.pack` while
//! preserving `engine.sqlite.pre-v3` as an instant rollback backup.

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

use conn_provider::{NativeConversation, RetentionEvidence, RetentionState, ThreadRetention};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde_json::Value;

use crate::{
    cold_pack::ColdPackStore, tool_tiering::tier_turn_item_payload, turn_store::TurnStore,
};

/// Default retention window in days (`14` days = 2 weeks).
pub const DEFAULT_RETENTION_DAYS: u64 = 14;

/// Environment variable configuring retention window in days (`CONN_RETENTION_DAYS`, `0` = off).
pub const RETENTION_DAYS_ENV: &str = "CONN_RETENTION_DAYS";

/// Minimum plausible Unix timestamp in ms (~2023-11-14) guarding against bogus VM clock jumps.
const MIN_PLAUSIBLE_EPOCH_MS: i64 = 1_700_000_000_000;

const MS_PER_DAY: i64 = 86_400_000;

/// Returns configured retention days (`None` when explicitly disabled with `0`).
#[must_use]
pub fn configured_retention_days() -> Option<u64> {
    match std::env::var(RETENTION_DAYS_ENV) {
        Ok(raw) => {
            let trimmed = raw.trim();
            if trimmed == "0"
                || trimmed.eq_ignore_ascii_case("off")
                || trimmed.eq_ignore_ascii_case("false")
            {
                None
            } else {
                Some(
                    trimmed
                        .parse::<u64>()
                        .unwrap_or(DEFAULT_RETENTION_DAYS)
                        .max(1),
                )
            }
        }
        Err(_) => Some(DEFAULT_RETENTION_DAYS),
    }
}

/// Summary of one periodic retention sweep.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RetentionReport {
    pub cold_files_removed: usize,
    pub cold_bytes_freed: u64,
    pub cold_refs_deleted: usize,
    pub threads_stubbed: usize,
    pub stubbed_threads: Vec<(String, u64)>,
    pub receipts_pruned: usize,
    pub vacuum_steps: usize,
    pub skipped_due_to_clock: bool,
}

/// Summary of one-shot offline [`compact_v2_storage`] execution.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CompactionReport {
    pub source_engine_bytes: u64,
    pub compacted_engine_bytes: u64,
    pub turns_v3_bytes: u64,
    pub cold_pack_bytes: u64,
    pub threads_kept_active: usize,
    pub threads_stubbed: usize,
    pub threads_protected_ancestors: usize,
    pub cold_fields_extracted: usize,
    pub backup_path: PathBuf,
}

/// Executes one bounded retention sweep over `turn_store` (cold pack expiry, settled-thread
/// stubbing, receipt TTL, and bounded incremental vacuum). Never touches provider JSONL files.
pub fn run_retention_sweep(
    turn_store: &TurnStore,
    v2_db_path: Option<&Path>,
    now_ms: i64,
    retention_days: u64,
    max_cold_bytes: u64,
) -> Result<RetentionReport, String> {
    let mut report = RetentionReport::default();
    if retention_days == 0 {
        return Ok(report);
    }
    if now_ms < MIN_PLAUSIBLE_EPOCH_MS {
        report.skipped_due_to_clock = true;
        return Ok(report);
    }

    let cutoff_ms = cutoff(now_ms, retention_days);
    let cutoff_day = ColdPackStore::utc_day_from_ms(cutoff_ms);

    // 1. Expire cold daily packs older than `retention_days` (across ALL threads, active or not)
    //    and enforce global `max_cold_bytes` ceiling.
    if let Some(cold) = turn_store.cold_store() {
        let mut removed_days = Vec::new();
        let age_stats = cold.prune_older_than(&cutoff_day)?;
        report.cold_files_removed += age_stats.files_removed;
        report.cold_bytes_freed = report
            .cold_bytes_freed
            .saturating_add(age_stats.bytes_freed);
        removed_days.extend(age_stats.removed_days);

        let cap_stats = cold.enforce_max_bytes(max_cold_bytes)?;
        report.cold_files_removed += cap_stats.files_removed;
        report.cold_bytes_freed = report
            .cold_bytes_freed
            .saturating_add(cap_stats.bytes_freed);
        removed_days.extend(cap_stats.removed_days);

        if !removed_days.is_empty() {
            report.cold_refs_deleted = turn_store.delete_cold_refs_for_days(&removed_days)?;
        }
    }

    // 2. Stub eligible settled threads older than `retention_days` in `turns-v3.sqlite`.
    let threads = turn_store.list_threads()?;
    // The legacy store decides for the threads it holds. A failed read of it defers stubbing to
    // a later sweep: it never passes for "no blockers" or "no history".
    let legacy = open_legacy(v2_db_path)?;
    let legacy_facts = match &legacy {
        Some(src) => Some(legacy_threads(src, cutoff_ms)?),
        None => None,
    };
    let drafts = turn_store.draft_threads()?;
    let kept = keeps(&threads, &drafts, legacy_facts.as_ref(), cutoff_ms).kept;
    let mut stubbed_this_pass = 0usize;
    for thread in &threads {
        if stubbed_this_pass >= 64 {
            break;
        }
        if thread.status == "pruned_stub" {
            continue;
        }
        if thread.updated_at_ms <= 0 || thread.updated_at_ms >= cutoff_ms {
            continue;
        }
        if kept.contains(&thread.thread_id) {
            continue;
        }
        // Never stub a thread with an active mid-turn draft, also one that started just now.
        if turn_store.read_active_draft(&thread.thread_id)?.is_some() {
            continue;
        }
        // The stub records its boundary once. It is confirmed only when a read of the legacy
        // store found none of the thread's history (it was cleaned, or is an empty shell), so a
        // later import takes all it then holds; otherwise only turns that start after the stub.
        let confirmed = match &legacy {
            Some(src) => crate::turn_store::legacy_history_empty(src, &thread.thread_id)?,
            None => false,
        };
        if let Some(new_gen) =
            turn_store.stub_settled_thread(&thread.thread_id, now_ms, confirmed)?
        {
            report.threads_stubbed += 1;
            report
                .stubbed_threads
                .push((thread.thread_id.clone(), new_gen));
            stubbed_this_pass += 1;
        }
    }

    // 3. Prune expired receipts (> retention_days) in bounded batch.
    report.receipts_pruned = turn_store.prune_expired_receipts(cutoff_ms, 2000)?;

    // 4. Reclaim freed SQLite pages incrementally when anything was deleted.
    if report.threads_stubbed > 0 || report.cold_refs_deleted > 0 || report.receipts_pruned > 0 {
        report.vacuum_steps = turn_store.incremental_vacuum(256)?;
    }

    Ok(report)
}

/// The legacy store, when one is configured and exists. A store that cannot be opened is an
/// error, not "no legacy store".
fn open_legacy(path: Option<&Path>) -> Result<Option<Connection>, String> {
    let Some(path) = path else {
        return Ok(None);
    };
    if !path
        .try_exists()
        .map_err(|e| format!("retention: legacy store: {e}"))?
    {
        return Ok(None);
    }
    Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map(Some)
    .map_err(|e| format!("retention: open legacy store: {e}"))
}

/// What the legacy store says about its threads at one cutoff.
#[derive(Default)]
struct LegacyThreads {
    live: HashSet<String>,
    deleted: HashSet<String>,
    /// Those of `live` that may expire by the rule the engine's own sweep applies
    /// ([`crate::store::expiring_threads`]: settled or archived, unpinned, quiet, no open run,
    /// held queue or unsettled effect, and no kept thread in its lineage).
    expiring: HashSet<String>,
    /// Those of `live` that are recent, pinned or have open work, settled or not.
    busy: HashSet<String>,
    /// The threads each record names as its lineage.
    parents: HashMap<String, Vec<String>>,
}

fn legacy_threads(src: &Connection, cutoff_ms: i64) -> Result<LegacyThreads, String> {
    let cutoff = u64::try_from(cutoff_ms).unwrap_or(0);
    let fail = |e: rusqlite::Error| format!("retention: legacy threads: {e}");
    let mut out = LegacyThreads::default();
    let mut stmt = src
        .prepare("SELECT id, deleted, activity_at, thread FROM threads")
        .map_err(fail)?;
    let mut rows = stmt.query([]).map_err(fail)?;
    while let Some(row) = rows.next().map_err(fail)? {
        let id: String = row.get(0).map_err(fail)?;
        if row.get::<_, i64>(1).map_err(fail)? != 0 {
            out.deleted.insert(id);
            continue;
        }
        let activity_at: String = row.get(2).map_err(fail)?;
        let text: String = row.get(3).map_err(fail)?;
        let record: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if !record.is_object()
            || !crate::store::is_quiet(&record, &activity_at, cutoff)
            || crate::store::has_open_work(src, &id)?
        {
            out.busy.insert(id.clone());
        }
        let parents = crate::store::lineage(&record).map(str::to_owned).collect();
        out.parents.insert(id.clone(), parents);
        out.live.insert(id);
    }
    out.expiring = crate::store::expiring_threads(src, cutoff)?
        .into_iter()
        .collect();
    Ok(out)
}

/// The threads retention holds on to, each set with every lineage ancestor of its threads
/// (`lineage.parentThreadId`, `lineage.rootThreadId`, `forkedFrom.threadId`,
/// `delegatedFrom.threadId`), so a retained child never loses what it points at.
struct Keeps {
    /// Threads that must not be stubbed: the protected ones, and any thread the legacy store
    /// holds that its rule does not let expire.
    kept: HashSet<String>,
    /// Threads with activity `>= cutoff_ms`, open work, a turn still running (`active_draft`), a
    /// non-idle status or a pinned record (`pinnedAt`, as the engine writes it), and every
    /// ancestor of a kept thread, also of one that is only quiet.
    protected: HashSet<String>,
}

fn keeps(
    threads: &[crate::turn_store::StoredThread],
    drafts: &HashSet<String>,
    legacy: Option<&LegacyThreads>,
    cutoff_ms: i64,
) -> Keeps {
    let mut parents = legacy.map(|l| l.parents.clone()).unwrap_or_default();
    let mut protected: HashSet<String> = drafts.clone();
    for t in threads {
        let record: Value = serde_json::from_slice(&t.meta_blob).unwrap_or(Value::Null);
        parents
            .entry(t.thread_id.clone())
            .or_default()
            .extend(crate::store::lineage(&record).map(str::to_owned));
        let pinned = record.get("pinnedAt").is_some_and(|v| !v.is_null());
        // A stub has expired already: on its own it holds neither itself nor an ancestor.
        let at_rest = matches!(
            t.status.as_str(),
            "idle" | "completed" | "settled" | "pruned_stub"
        );
        if pinned || t.updated_at_ms >= cutoff_ms || !at_rest {
            protected.insert(t.thread_id.clone());
        }
    }
    let mut kept = protected.clone();
    if let Some(legacy) = legacy {
        protected.extend(legacy.busy.iter().cloned());
        kept.extend(legacy.live.difference(&legacy.expiring).cloned());
    }
    let kept = with_ancestors(kept, &parents);
    // `kept` has all ancestors, so the direct ones are enough. A root names itself as its root.
    for id in &kept {
        let above = parents.get(id).into_iter().flatten();
        protected.extend(above.filter(|above| *above != id).cloned());
    }
    Keeps { kept, protected }
}

/// `threads` and their transitive lineage ancestors.
fn with_ancestors(
    mut threads: HashSet<String>,
    parents: &HashMap<String, Vec<String>>,
) -> HashSet<String> {
    let mut stack: Vec<String> = threads.iter().cloned().collect();
    while let Some(cur) = stack.pop() {
        for ancestor in parents.get(&cur).into_iter().flatten() {
            if threads.insert(ancestor.clone()) {
                stack.push(ancestor.clone());
            }
        }
    }
    threads
}

/// What the sweeps left of every thread, for providers that keep files per thread: the one
/// answer to "may this go". It reads the state of both stores, so it covers stubs of any
/// earlier sweep. A thread is `Expired` only once its history is gone everywhere: stubbed in the
/// turn store when that holds it, and cleaned in the legacy store when that does
/// (`legacy_cleanup`, no rows left). `None` when retention is off or the clock is not plausible;
/// a store that cannot be read is an error, never "nothing is protected". Without a turn store
/// nothing tells its drafts and stubs, so every thread but a deleted one is protected.
pub fn retention_evidence(
    turn_store: Option<&TurnStore>,
    v2_db_path: Option<&Path>,
    now_ms: i64,
    retention_days: u64,
) -> Result<Option<RetentionEvidence>, String> {
    if retention_days == 0 || now_ms < MIN_PLAUSIBLE_EPOCH_MS {
        return Ok(None);
    }
    let cutoff_ms = cutoff(now_ms, retention_days);
    let (threads, drafts, prunes) = match turn_store {
        Some(store) => (
            store.list_threads()?,
            store.draft_threads()?,
            store.thread_prunes()?,
        ),
        None => Default::default(),
    };
    let src = open_legacy(v2_db_path)?;
    // One snapshot for all reads of the legacy store.
    let src = match &src {
        Some(src) => Some(
            src.unchecked_transaction()
                .map_err(|e| format!("retention: legacy snapshot: {e}"))?,
        ),
        None => None,
    };
    let legacy = match &src {
        Some(src) => Some(legacy_threads(src, cutoff_ms)?),
        None => None,
    };
    let Keeps { kept, protected } = keeps(&threads, &drafts, legacy.as_ref(), cutoff_ms);
    let stubs: HashMap<&str, bool> = threads
        .iter()
        .map(|t| (t.thread_id.as_str(), t.status == "pruned_stub"))
        .collect();

    let mut ids: Vec<&str> = stubs.keys().copied().collect();
    if let Some(legacy) = &legacy {
        ids.extend(legacy.live.iter().map(String::as_str));
        ids.extend(legacy.deleted.iter().map(String::as_str));
    }
    ids.sort_unstable();
    ids.dedup();

    let mut evidence = RetentionEvidence {
        cutoff_ms,
        threads: Vec::with_capacity(ids.len()),
    };
    for id in ids {
        let (generation, stubbed_ms) = prunes.get(id).copied().unwrap_or((1, None));
        let mut pruned_at_ms = stubbed_ms;
        let mut conversations = Vec::new();
        let mut cleaned = true;
        let in_legacy = |set: fn(&LegacyThreads) -> &HashSet<String>| {
            legacy.as_ref().is_some_and(|l| set(l).contains(id))
        };
        let deleted = in_legacy(|l| &l.deleted);
        if let Some(src) = &src
            && (deleted || in_legacy(|l| &l.live))
        {
            let (cleaned_ms, found) = provider_conversations(src, id)?;
            pruned_at_ms = pruned_at_ms.max(cleaned_ms);
            conversations = found;
            cleaned = deleted || !crate::store::needs_cleanup(src, id)?;
        }
        let state = if deleted {
            RetentionState::Deleted
        } else if turn_store.is_none() || protected.contains(id) {
            RetentionState::Protected
        } else if !kept.contains(id) && cleaned && stubs.get(id).copied().unwrap_or(true) {
            RetentionState::Expired
        } else {
            RetentionState::Quiet
        };
        evidence.threads.push(ThreadRetention {
            thread_id: id.to_owned(),
            generation,
            state,
            pruned_at_ms,
            conversations,
        });
    }
    Ok(Some(evidence))
}

/// Every provider conversation of a legacy thread, from its `legacy_cleanup` evidence and the
/// rows it still has, and when it was last cleaned.
fn provider_conversations(
    src: &Connection,
    thread_id: &str,
) -> Result<(Option<i64>, Vec<NativeConversation>), String> {
    let fail = |e: rusqlite::Error| format!("retention: provider conversations: {e}");
    let recorded: Option<(i64, String)> = src
        .prepare_cached("SELECT cleaned_ms, providers FROM legacy_cleanup WHERE thread_id = ?1")
        .map_err(fail)?
        .query_row([thread_id], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()
        .map_err(fail)?;
    let mut rows: Vec<Value> = Vec::new();
    if let Some((_, text)) = &recorded {
        rows = serde_json::from_str(text)
            .map_err(|_| "retention: provider conversations: unreadable evidence".to_owned())?;
    }
    let mut stmt = src
        .prepare_cached(
            "SELECT body FROM entities WHERE thread_id = ?1 AND kind = 'providerThreads'",
        )
        .map_err(fail)?;
    for body in stmt
        .query_map([thread_id], |row| row.get::<_, String>(0))
        .map_err(fail)?
    {
        rows.push(
            serde_json::from_str(&body.map_err(fail)?)
                .map_err(|_| "retention: provider conversations: unreadable row".to_owned())?,
        );
    }
    let mut found: Vec<NativeConversation> = rows
        .iter()
        .filter_map(|row| {
            Some(NativeConversation {
                provider_instance_id: row["providerInstanceId"].as_str()?.to_owned(),
                native_id: row["nativeThreadRef"]["nativeId"].as_str()?.to_owned(),
            })
        })
        .collect();
    found.sort_unstable();
    found.dedup();
    Ok((recorded.map(|(ms, _)| ms), found))
}

/// The start of the retention window.
fn cutoff(now_ms: i64, retention_days: u64) -> i64 {
    now_ms.saturating_sub(
        i64::try_from(retention_days)
            .unwrap_or(14)
            .saturating_mul(MS_PER_DAY),
    )
}

/// Offline / restart one-shot compaction of `<state_dir>/engine.sqlite` into:
/// - A fresh compact `<state_dir>/engine.sqlite` (tiered `8 KiB` inline cap, only latest event per
///   entity for retained threads, durable stubs for `> retention_days` settled threads,
///   `auto_vacuum = INCREMENTAL`)
/// - Populated `<state_dir>/turns-v3.sqlite` + `<state_dir>/cold/YYYY-MM-DD.pack`
/// - Preserved `<state_dir>/engine.sqlite.pre-v3` backup for instant rollback.
///
/// MUST be invoked while `conn-server` is stopped (no live writer on `engine.sqlite`).
pub fn compact_v2_storage(
    state_dir: &Path,
    retention_days: u64,
    now_ms: i64,
) -> Result<CompactionReport, String> {
    let engine_path = state_dir.join("engine.sqlite");
    if !engine_path.exists() {
        return Err(format!(
            "compact_v2_storage: {} does not exist",
            engine_path.display()
        ));
    }
    let source_engine_bytes = file_and_wal_bytes(&engine_path);
    // What is moved to the turn store and the cold packs is not upgraded there, so the source is
    // upgraded first.
    drop(crate::store::Store::open(&engine_path).map_err(|e| format!("compact: upgrade: {e}"))?);
    let cutoff_ms = if retention_days > 0 && now_ms >= MIN_PLAUSIBLE_EPOCH_MS {
        Some(now_ms.saturating_sub(i64::try_from(retention_days).unwrap_or(14) * MS_PER_DAY))
    } else {
        None
    };

    let src = Connection::open_with_flags(
        &engine_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("compact: open source: {e}"))?;

    // 1. Open fresh `turns-v3.sqlite` (and `cold/`) and stream v2 -> v3 with tiering + retention.
    let turns_v3_path = state_dir.join("turns-v3.sqlite");
    let turn_store = TurnStore::open(&turns_v3_path)?;
    let _mig = turn_store.migrate_from_v2_sqlite_with_options(&engine_path, cutoff_ms, now_ms)?;

    // 2. Inspect threads & compute retained vs stubbed sets (respecting transitive fork lineage!).
    let all_threads: Vec<(String, String, i64, String, String, Option<String>)> = {
        let mut stmt = src
            .prepare("SELECT id, project_id, deleted, activity_at, thread, shell FROM threads")
            .map_err(|e| format!("compact: select threads: {e}"))?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            })
            .map_err(|e| format!("compact: select threads: {e}"))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| format!("compact: select threads: {e}"))?
    };

    // Threads stubbed here are the ones the engine's own sweep would expire
    // ([`crate::store::expiring_threads`]); every other live thread is kept whole. Those whose
    // record expires but stay for their lineage or open work count as protected.
    let expiring: HashSet<String> = match cutoff_ms {
        Some(cutoff) => crate::store::expiring_threads(&src, u64::try_from(cutoff).unwrap_or(0))?
            .into_iter()
            .collect(),
        None => HashSet::new(),
    };
    let mut keep_active: HashSet<String> = HashSet::new();
    let mut protected_ancestors = 0usize;
    for (tid, _, deleted, activity_at, thread_json, _) in &all_threads {
        if *deleted != 0 || expiring.contains(tid) {
            continue;
        }
        keep_active.insert(tid.clone());
        let record: Value = serde_json::from_str(thread_json).unwrap_or(Value::Null);
        if let Some(cutoff) = cutoff_ms
            && crate::store::expires(&record, activity_at, u64::try_from(cutoff).unwrap_or(0))
        {
            protected_ancestors += 1;
        }
    }

    // 3. Build brand-new compacted `engine.sqlite.compact` with `auto_vacuum = INCREMENTAL`.
    let compact_path = state_dir.join("engine.sqlite.compact");
    let _ = fs::remove_file(&compact_path);
    let _ = fs::remove_file(state_dir.join("engine.sqlite.compact-wal"));
    let _ = fs::remove_file(state_dir.join("engine.sqlite.compact-shm"));

    let mut dst =
        Connection::open(&compact_path).map_err(|e| format!("compact: open dest: {e}"))?;
    dst.execute_batch(
        "PRAGMA auto_vacuum = INCREMENTAL;
         PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA temp_store = MEMORY;
         PRAGMA foreign_keys = OFF;",
    )
    .map_err(|e| format!("compact: dest pragmas: {e}"))?;

    // Clone exact DDL (tables, virtual tables, indexes, triggers) from source `sqlite_master`.
    // Create tables first (excluding FTS5 shadow tables which are auto-created by the virtual table),
    // then indexes and triggers after bulk load for maximum speed.
    let ddl_rows: Vec<(String, String, String)> = {
        let mut stmt = src
            .prepare(
                "SELECT type, name, sql FROM sqlite_master
                 WHERE sql IS NOT NULL
                   AND name NOT LIKE 'sqlite_%'
                   AND name NOT LIKE 'message_search_%'
                 ORDER BY CASE type WHEN 'table' THEN 1 WHEN 'index' THEN 2 ELSE 3 END, name",
            )
            .map_err(|e| format!("compact: read ddl: {e}"))?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(|e| format!("compact: read ddl: {e}"))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| format!("compact: read ddl: {e}"))?
    };

    for (typ, _, sql) in &ddl_rows {
        if typ == "table" {
            dst.execute_batch(&format!("{sql};"))
                .map_err(|e| format!("compact: create table: {e} ({sql})"))?;
        }
    }

    // Copy small control-plane tables verbatim.
    for table in [
        "meta",
        "projects",
        "scratch_project",
        "fork_history",
        "settle_scripts",
        "attention_outbox",
        "attention_sent",
        "effect_outbox",
        "thread_push_outbox",
        "mcp_app_model_context",
        "thread_context_windows",
        "shell_changes",
        "turn_item_positions",
        "legacy_cleanup",
        "orbit_tasks",
        "orbit_task_completions",
        "orbit_task_pr_links",
        "orbit_task_wake_deliveries",
    ] {
        copy_table(&src, &mut dst, table, None)?;
    }

    // Receipts by the sweep's own rule ([`crate::store::expired_receipt_sql`]): every one inside
    // the window or of unfinished work, however many there are and whatever sequence each
    // answers. A source whose receipts keep no time yet, or no retention, copies them all.
    {
        let has_time: bool = src
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('receipts') WHERE name = 'created_ms')",
                [],
                |r| r.get(0),
            )
            .map_err(|e| format!("compact: receipt columns: {e}"))?;
        let expired = crate::store::expired_receipt_sql();
        let leave_out = cutoff_ms
            .filter(|_| has_time)
            .map(|cutoff| (expired.as_str(), cutoff));
        copy_table(&src, &mut dst, "receipts", leave_out)?;
    }

    // Copy threads: active/protected kept verbatim; >14d settled marked with `prunedAt` stub metadata.
    let mut threads_kept_active = 0usize;
    let mut threads_stubbed = 0usize;
    let mut cold_fields_extracted = 0usize;
    let pruned_iso = jiff::Timestamp::from_millisecond(now_ms)
        .map(|t| t.to_string())
        .unwrap_or_default();
    // Stubbed threads keep no history rows here; each gets its cleanup evidence and boundary
    // below, as the live sweep writes them (`store/maintenance.rs`).
    let mut stubbed_records: Vec<(String, Value)> = Vec::new();

    {
        let tx = dst
            .transaction()
            .map_err(|e| format!("compact: threads tx: {e}"))?;
        let mut ins = tx
            .prepare(
                "INSERT INTO threads (id, project_id, deleted, activity_at, thread, shell)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )
            .map_err(|e| format!("compact: ins threads: {e}"))?;
        for (tid, pid, deleted, act, thread_json, shell_json) in &all_threads {
            if *deleted != 0 || keep_active.contains(tid) {
                ins.execute(params![tid, pid, deleted, act, thread_json, shell_json])
                    .map_err(|e| format!("compact: insert thread: {e}"))?;
                if *deleted == 0 {
                    threads_kept_active += 1;
                }
            } else {
                let mut val: Value = serde_json::from_str(thread_json).unwrap_or(Value::Null);
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("prunedAt".to_owned(), Value::String(pruned_iso.clone()));
                }
                let stub_json = serde_json::to_string(&val).unwrap_or_else(|_| thread_json.clone());
                ins.execute(params![tid, pid, 0i64, act, stub_json, shell_json])
                    .map_err(|e| format!("compact: insert stub thread: {e}"))?;
                stubbed_records.push((tid.clone(), val));
                threads_stubbed += 1;
            }
        }
        drop(ins);
        tx.commit()
            .map_err(|e| format!("compact: commit threads: {e}"))?;
    }

    // Stream retained threads ONE AT A TIME: tier `>= 8 KiB` `turnItems` into `ColdPackStore`
    // and copy compact `entities`, `history_rows`, `message_keys`/`message_search`, and ONLY the
    // single newest `events` row per current entity sequence (eliminating 100% of old event bloat!).
    let mut retained_sorted: Vec<String> = keep_active.into_iter().collect();
    retained_sorted.sort();
    let pack_day_default = ColdPackStore::utc_day_from_ms(now_ms);

    // The newest event left out of a kept thread: `afterSequence` resumes from before it get a
    // snapshot, as after a live prune.
    let mut pruned_through = 0i64;
    for tid in &retained_sorted {
        let mut seqs_to_keep: HashSet<i64> = HashSet::new();
        let tx = dst
            .transaction()
            .map_err(|e| format!("compact: thread {tid} tx: {e}"))?;

        // Entities (with 8 KiB tiering on `turnItems`).
        {
            let mut stmt = src
                .prepare(
                    "SELECT kind, id, first_seq, seq, ordinal, body
                     FROM entities WHERE thread_id = ?1",
                )
                .map_err(|e| format!("compact: select entities: {e}"))?;
            let rows = stmt
                .query_map([tid], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, Option<i64>>(4)?,
                        r.get::<_, String>(5)?,
                    ))
                })
                .map_err(|e| format!("compact: select entities: {e}"))?;
            let mut ins = tx
                .prepare(
                    "INSERT INTO entities (thread_id, kind, id, first_seq, seq, ordinal, body)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                )
                .map_err(|e| format!("compact: ins entities: {e}"))?;
            for row in rows {
                let (kind, id, first_seq, seq, ordinal, mut body) =
                    row.map_err(|e| format!("compact: entity row: {e}"))?;
                seqs_to_keep.insert(seq);
                if kind == "turnItems"
                    && body.len() > crate::tool_tiering::INLINE_TOOL_THRESHOLD_BYTES
                    && let Ok(mut val) = serde_json::from_str::<Value>(&body)
                {
                    let extracted = tier_turn_item_payload(&mut val);
                    if !extracted.is_empty() {
                        let day = val["updatedAt"]
                            .as_str()
                            .or_else(|| val["createdAt"].as_str())
                            .and_then(parse_iso_ms)
                            .map(ColdPackStore::utc_day_from_ms)
                            .unwrap_or_else(|| pack_day_default.clone());
                        cold_fields_extracted +=
                            turn_store.store_cold_fields(tid, &id, &day, now_ms, &extracted)?;
                        if let Ok(compact_body) = serde_json::to_string(&val) {
                            body = compact_body;
                        }
                    }
                }
                ins.execute(params![tid, kind, id, first_seq, seq, ordinal, body])
                    .map_err(|e| format!("compact: insert entity: {e}"))?;
            }
        }

        // `history_rows` for this retained thread.
        {
            let mut stmt = src
                .prepare(
                    "SELECT kind, id, ordinal, first_seq, descriptor
                     FROM history_rows WHERE thread_id = ?1",
                )
                .map_err(|e| format!("compact: select history_rows: {e}"))?;
            let rows = stmt
                .query_map([tid], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, String>(4)?,
                    ))
                })
                .map_err(|e| format!("compact: select history_rows: {e}"))?;
            let mut ins = tx
                .prepare(
                    "INSERT INTO history_rows (thread_id, kind, id, ordinal, first_seq, descriptor)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                )
                .map_err(|e| format!("compact: ins history_rows: {e}"))?;
            for row in rows {
                let (kind, id, ordinal, first_seq, descriptor) =
                    row.map_err(|e| format!("compact: hr row: {e}"))?;
                ins.execute(params![tid, kind, id, ordinal, first_seq, descriptor])
                    .map_err(|e| format!("compact: insert hr: {e}"))?;
            }
        }

        // `message_keys` + `message_search` FTS5 for this retained thread.
        {
            let mut stmt = src
                .prepare(
                    "SELECT mk.id, mk.message_id, ms.text
                     FROM message_keys mk
                     LEFT JOIN message_search ms ON ms.rowid = mk.id
                     WHERE mk.thread_id = ?1",
                )
                .map_err(|e| format!("compact: select msg_keys: {e}"))?;
            let rows = stmt
                .query_map([tid], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                })
                .map_err(|e| format!("compact: select msg_keys: {e}"))?;
            let mut ins_mk = tx
                .prepare("INSERT INTO message_keys (id, thread_id, message_id) VALUES (?1, ?2, ?3)")
                .map_err(|e| format!("compact: ins mk: {e}"))?;
            let mut ins_ms = tx
                .prepare("INSERT INTO message_search (rowid, text) VALUES (?1, ?2)")
                .map_err(|e| format!("compact: ins ms: {e}"))?;
            for row in rows {
                let (id, msg_id, text) = row.map_err(|e| format!("compact: mk row: {e}"))?;
                ins_mk
                    .execute(params![id, tid, msg_id])
                    .map_err(|e| format!("compact: insert mk: {e}"))?;
                if let Some(t) = text {
                    ins_ms
                        .execute(params![id, t])
                        .map_err(|e| format!("compact: insert ms: {e}"))?;
                }
            }
        }

        // Events by the live prune's rule ([`crate::store::outlives_its_row`]): the one that last
        // wrote each current row (with tiered `turn-item.updated` payloads), and every one that
        // writes no row or that receipts and checkpoints read. Resumes from an older cursor
        // then still get what changed, without the superseded historical dumps. Of the
        // `thread.pull-request-synced` events, each with the whole thread, only the newest stays:
        // a resume from before any of them gets that one.
        {
            let newest_sync: i64 = src
                .query_row(
                    "SELECT COALESCE(MAX(seq), 0) FROM events
                     WHERE thread_id = ?1 AND type = 'thread.pull-request-synced'",
                    [tid],
                    |r| r.get(0),
                )
                .map_err(|e| format!("compact: newest sync: {e}"))?;
            let mut stmt = src
                .prepare(
                    "SELECT seq, command_id, type, streaming, event
                     FROM events WHERE thread_id = ?1",
                )
                .map_err(|e| format!("compact: select events: {e}"))?;
            let mut rows = stmt
                .query([tid])
                .map_err(|e| format!("compact: select events: {e}"))?;
            let mut ins = tx
                .prepare(INSERT_EVENT_SQL)
                .map_err(|e| format!("compact: ins events: {e}"))?;
            let ev_err = |e: rusqlite::Error| format!("compact: ev row: {e}");
            while let Some(row) = rows.next().map_err(ev_err)? {
                let seq: i64 = row.get(0).map_err(ev_err)?;
                let typ: String = row.get(2).map_err(ev_err)?;
                let superseded_sync = typ == "thread.pull-request-synced" && seq < newest_sync;
                if superseded_sync
                    || !(seqs_to_keep.contains(&seq) || crate::store::outlives_its_row(&typ))
                {
                    pruned_through = pruned_through.max(seq);
                    continue;
                }
                let cmd_id: Option<String> = row.get(1).map_err(ev_err)?;
                let streaming: i64 = row.get(3).map_err(ev_err)?;
                let mut ev_json: String = row.get(4).map_err(ev_err)?;
                if typ == "turn-item.updated"
                    && ev_json.len() > crate::tool_tiering::INLINE_TOOL_THRESHOLD_BYTES
                    && let Ok(mut ev) = serde_json::from_str::<Value>(&ev_json)
                {
                    if let Some(payload) = ev.get_mut("payload") {
                        let _ = tier_turn_item_payload(payload);
                    } else {
                        let _ = tier_turn_item_payload(&mut ev);
                    }
                    if let Ok(compact_ev) = serde_json::to_string(&ev) {
                        ev_json = compact_ev;
                    }
                }
                ins.execute(params![seq, tid, cmd_id, typ, streaming, ev_json])
                    .map_err(|e| format!("compact: insert event: {e}"))?;
            }
        }

        tx.commit()
            .map_err(|e| format!("compact: commit thread {tid}: {e}"))?;
    }

    if pruned_through > 0 {
        dst.execute(
            "INSERT INTO meta (key, value) VALUES ('events_pruned_through', ?1)
             ON CONFLICT(key) DO UPDATE SET value = MAX(value, excluded.value)",
            [pruned_through],
        )
        .map_err(|e| format!("compact: prune mark: {e}"))?;
    }
    let deleted: Vec<&str> = all_threads
        .iter()
        .filter(|(_, _, deleted, ..)| *deleted != 0)
        .map(|(tid, ..)| tid.as_str())
        .collect();
    let stubbed = stubbed_records.iter().map(|(tid, _)| tid.as_str());
    copy_gone_thread_events(&src, &mut dst, stubbed.chain(deleted.iter().copied()))?;

    write_cleanup_evidence(&src, &dst, &stubbed_records, &deleted, now_ms, &pruned_iso)?;

    // Preserve monotonic max sequence anchor in `events` so `next_seq` never regresses!
    // After the boundaries: they are past every source sequence already, and an anchor before one
    // would be a stubbed thread's event for the next sweep to clean again.
    let max_src_seq: i64 = src
        .query_row("SELECT COALESCE(MAX(seq), 0) FROM events", [], |r| r.get(0))
        .unwrap_or(0);
    let max_dst_seq: i64 = dst
        .query_row("SELECT COALESCE(MAX(seq), 0) FROM events", [], |r| r.get(0))
        .unwrap_or(0);
    if max_src_seq > max_dst_seq
        && let Ok((seq, tid, cid, typ, streaming, ev)) = src.query_row(
            "SELECT seq, thread_id, command_id, type, streaming, event FROM events WHERE seq = ?1",
            [max_src_seq],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, String>(5)?,
                ))
            },
        )
    {
        let _ = dst.execute(
            "INSERT OR IGNORE INTO events (seq, thread_id, command_id, type, streaming, event)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![seq, tid, cid, typ, streaming, ev],
        );
    }

    // Recreate all indexes and triggers on `engine.sqlite.compact`.
    for (typ, _, sql) in &ddl_rows {
        if typ != "table" {
            dst.execute_batch(&format!("{sql};"))
                .map_err(|e| format!("compact: create {typ}: {e} ({sql})"))?;
        }
    }

    // The rows are at the source's schema version: a store that says so opens without running
    // the upgrade steps again.
    let version: i64 = src
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(|e| format!("compact: schema version: {e}"))?;
    dst.execute_batch(&format!("PRAGMA user_version = {version}"))
        .map_err(|e| format!("compact: schema version: {e}"))?;

    // Verify integrity and checkpoint WAL on destination DB before swapping!
    let integrity: String = dst
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .map_err(|e| format!("compact: integrity_check: {e}"))?;
    if integrity != "ok" {
        return Err(format!("compact: integrity_check failed: {integrity}"));
    }
    dst.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .map_err(|e| format!("compact: checkpoint dest: {e}"))?;
    drop(dst);
    drop(src);

    turn_store.checkpoint_wal()?;

    // Atomic swap preserving `engine.sqlite.pre-v3` rollback backup!
    let backup_path = state_dir.join("engine.sqlite.pre-v3");
    if backup_path.exists() {
        let _ = fs::remove_file(&backup_path);
    }
    fs::rename(&engine_path, &backup_path).map_err(|e| format!("compact: backup rename: {e}"))?;
    let _ = fs::remove_file(state_dir.join("engine.sqlite-wal"));
    let _ = fs::remove_file(state_dir.join("engine.sqlite-shm"));
    fs::rename(&compact_path, &engine_path).map_err(|e| format!("compact: promote rename: {e}"))?;
    let _ = fs::remove_file(state_dir.join("engine.sqlite.compact-wal"));
    let _ = fs::remove_file(state_dir.join("engine.sqlite.compact-shm"));

    let compacted_engine_bytes = file_and_wal_bytes(&engine_path);
    let turns_v3_bytes = file_and_wal_bytes(&turns_v3_path);
    let cold_pack_bytes = turn_store
        .cold_store()
        .and_then(|c| c.list_packs().ok())
        .map_or(0, |packs| packs.iter().map(|(_, _, sz)| *sz).sum());

    Ok(CompactionReport {
        source_engine_bytes,
        compacted_engine_bytes,
        turns_v3_bytes,
        cold_pack_bytes,
        threads_kept_active,
        threads_stubbed,
        threads_protected_ancestors: protected_ancestors,
        cold_fields_extracted,
        backup_path,
    })
}

const INSERT_EVENT_SQL: &str = "INSERT INTO events
   (seq, thread_id, command_id, type, streaming, event)
 VALUES (?1, ?2, ?3, ?4, ?5, ?6)";

/// The events of threads whose rows the compaction leaves out, stubbed or deleted, by the live
/// cleanup's rule ([`crate::store::kept_event_sql`]): the ones receipts and checkpoints read,
/// and the last `thread.deleted`.
fn copy_gone_thread_events<'a>(
    src: &Connection,
    dst: &mut Connection,
    threads: impl Iterator<Item = &'a str>,
) -> Result<(), String> {
    let fail = |e: rusqlite::Error| format!("compact: events of gone threads: {e}");
    let tx = dst.transaction().map_err(fail)?;
    {
        let mut select = src
            .prepare(&format!(
                "SELECT e.seq, e.command_id, e.type, e.streaming, e.event FROM events e
                 WHERE e.thread_id = ?1 AND {}",
                crate::store::kept_event_sql()
            ))
            .map_err(fail)?;
        let mut insert = tx.prepare(INSERT_EVENT_SQL).map_err(fail)?;
        for thread in threads {
            let mut rows = select.query([thread]).map_err(fail)?;
            while let Some(row) = rows.next().map_err(fail)? {
                insert
                    .execute(params![
                        row.get::<_, i64>(0).map_err(fail)?,
                        thread,
                        row.get::<_, Option<String>>(1).map_err(fail)?,
                        row.get::<_, String>(2).map_err(fail)?,
                        row.get::<_, i64>(3).map_err(fail)?,
                        row.get::<_, String>(4).map_err(fail)?,
                    ])
                    .map_err(fail)?;
            }
        }
    }
    tx.commit().map_err(fail)
}

/// The `legacy_cleanup` evidence of every thread whose rows the compaction leaves out: its
/// highest run ordinal, so an id created again never gets a run id or root node twice, and its
/// provider conversations, merged with an earlier list. A stubbed thread also gets a
/// `thread.created` boundary after every source sequence, so a client resuming from any cursor
/// gets a fresh snapshot. A deleted one gets none: its `thread.deleted` ends every resume.
fn write_cleanup_evidence(
    src: &Connection,
    dst: &Connection,
    stubbed: &[(String, Value)],
    deleted: &[&str],
    now_ms: i64,
    now_iso: &str,
) -> Result<(), String> {
    let fail = |e: rusqlite::Error| format!("compact: cleanup evidence: {e}");
    let max_seq = |conn: &Connection| -> Result<i64, String> {
        conn.query_row("SELECT COALESCE(MAX(seq), 0) FROM events", [], |r| r.get(0))
            .map_err(fail)
    };
    let mut seq = max_seq(src)?.max(max_seq(dst)?);
    dst.execute_batch(crate::store::LEGACY_CLEANUP_SCHEMA)
        .map_err(fail)?;
    let tx = dst.unchecked_transaction().map_err(fail)?;
    for (tid, record) in stubbed {
        seq += 1;
        let mut event = serde_json::json!({
            "id": format!("event:{seq}"), "threadId": tid, "occurredAt": now_iso,
            "type": "thread.created", "payload": record,
        });
        if record["providerInstanceId"].is_string() {
            event["providerInstanceId"] = record["providerInstanceId"].clone();
        }
        tx.execute(
            INSERT_EVENT_SQL,
            params![
                seq,
                tid,
                None::<String>,
                "thread.created",
                0i64,
                event.to_string()
            ],
        )
        .map_err(fail)?;
        record_cleanup(src, &tx, tid, seq, now_ms).map_err(fail)?;
    }
    for tid in deleted {
        let through: i64 = src
            .query_row(
                "SELECT COALESCE(MAX(seq), 0) FROM events WHERE thread_id = ?1",
                [tid],
                |r| r.get(0),
            )
            .map_err(fail)?;
        record_cleanup(src, &tx, tid, through, now_ms).map_err(fail)?;
    }
    tx.commit().map_err(fail)
}

/// Writes one thread's `legacy_cleanup` row from its source rows, over the one an earlier
/// cleanup left.
fn record_cleanup(
    src: &Connection,
    dst: &Connection,
    thread_id: &str,
    through_seq: i64,
    now_ms: i64,
) -> rusqlite::Result<()> {
    let run_ordinal: i64 = src.query_row(
        "SELECT COALESCE(MAX(ordinal), 0) FROM entities WHERE thread_id = ?1 AND kind = 'runs'",
        [thread_id],
        |r| r.get(0),
    )?;
    let mut stmt = src.prepare_cached(
        "SELECT body FROM entities WHERE thread_id = ?1 AND kind = 'providerThreads'",
    )?;
    let providers = stmt
        .query_map([thread_id], |r| r.get::<_, String>(0))?
        .map(|body| {
            let p: Value = serde_json::from_str(&body?).unwrap_or(Value::Null);
            Ok(serde_json::json!({"id": p["id"],
                "providerInstanceId": p["providerInstanceId"],
                "nativeThreadRef": p["nativeThreadRef"]}))
        })
        .collect::<rusqlite::Result<Vec<Value>>>()?;
    let earlier: Option<String> = dst
        .query_row(
            "SELECT providers FROM legacy_cleanup WHERE thread_id = ?1",
            [thread_id],
            |r| r.get(0),
        )
        .optional()?;
    dst.execute(
        "INSERT INTO legacy_cleanup (thread_id, cleaned_ms, through_seq, run_ordinal, providers)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(thread_id) DO UPDATE SET
           cleaned_ms = excluded.cleaned_ms,
           through_seq = MAX(legacy_cleanup.through_seq, excluded.through_seq),
           run_ordinal = MAX(legacy_cleanup.run_ordinal, excluded.run_ordinal),
           providers = excluded.providers",
        params![
            thread_id,
            now_ms,
            through_seq,
            run_ordinal,
            crate::store::merged_providers(earlier.as_deref(), providers)
        ],
    )?;
    Ok(())
}

/// Copies `table` with every column the source has: all its rows, or all but the ones
/// `leave_out` names, a condition on `r` with its one parameter.
fn copy_table(
    src: &Connection,
    dst: &mut Connection,
    table: &str,
    leave_out: Option<(&str, i64)>,
) -> Result<(), String> {
    let exists: bool = src
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
            [table],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if !exists {
        return Ok(());
    }
    let cols: Vec<String> = {
        let mut stmt = src
            .prepare(&format!("PRAGMA table_info(\"{table}\")"))
            .map_err(|e| format!("compact: table_info {table}: {e}"))?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(1))
            .map_err(|e| format!("compact: table_info {table}: {e}"))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| format!("compact: table_info {table}: {e}"))?
    };
    if cols.is_empty() {
        return Ok(());
    }
    let col_list = cols
        .iter()
        .map(|c| format!("\"{c}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let placeholders = (1..=cols.len())
        .map(|i| format!("?{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let filter = leave_out.map_or(String::new(), |(sql, _)| format!(" WHERE NOT ({sql})"));
    let select_sql = format!("SELECT {col_list} FROM \"{table}\" AS r{filter}");
    let insert_sql =
        format!("INSERT OR IGNORE INTO \"{table}\" ({col_list}) VALUES ({placeholders})");

    let tx = dst
        .transaction()
        .map_err(|e| format!("compact: tx {table}: {e}"))?;
    let mut read_stmt = src
        .prepare(&select_sql)
        .map_err(|e| format!("compact: prepare read {table}: {e}"))?;
    let mut ins_stmt = tx
        .prepare(&insert_sql)
        .map_err(|e| format!("compact: prepare ins {table}: {e}"))?;
    let mut rows = read_stmt
        .query(rusqlite::params_from_iter(leave_out.map(|(_, arg)| arg)))
        .map_err(|e| format!("compact: query {table}: {e}"))?;
    while let Some(row) = rows
        .next()
        .map_err(|e| format!("compact: row {table}: {e}"))?
    {
        let mut vals: Vec<rusqlite::types::Value> = Vec::with_capacity(cols.len());
        for i in 0..cols.len() {
            vals.push(
                row.get(i)
                    .map_err(|e| format!("compact: col {table}[{i}]: {e}"))?,
            );
        }
        ins_stmt
            .execute(rusqlite::params_from_iter(vals.iter()))
            .map_err(|e| format!("compact: insert {table}: {e}"))?;
    }
    drop(ins_stmt);
    tx.commit()
        .map_err(|e| format!("compact: commit {table}: {e}"))?;
    Ok(())
}

fn file_and_wal_bytes(path: &Path) -> u64 {
    let main = fs::metadata(path).map_or(0, |m| m.len());
    let mut wal_os = path.as_os_str().to_os_string();
    wal_os.push("-wal");
    let wal = fs::metadata(Path::new(&wal_os)).map_or(0, |m| m.len());
    main.saturating_add(wal)
}

fn parse_iso_ms(s: &str) -> Option<i64> {
    s.parse::<jiff::Timestamp>()
        .ok()
        .map(|t| t.as_millisecond())
}

#[cfg(test)]
mod tests {
    use conn_proto::{Turn, TurnItem, TurnItemKind, TurnItemStatus, TurnStatus};
    use serde_json::json;

    use super::*;
    use crate::turn_store::StoredThread;

    #[test]
    fn retention_expires_cold_packs_and_stubs_settled_threads_while_protecting_fork_ancestors() {
        let uniq = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir =
            std::env::temp_dir().join(format!("conn-retention-test-{}-{uniq}", std::process::id()));
        let store = TurnStore::open(&dir.join("turns-v3.sqlite")).expect("open turn store");
        assert_eq!(
            store.auto_vacuum_mode().expect("auto_vacuum"),
            2,
            "fresh turns-v3.sqlite must use auto_vacuum=INCREMENTAL (2)"
        );

        let now_ms: i64 = 1_797_500_000_000; // ~2026-12-17
        let old_ms: i64 = now_ms - 20 * MS_PER_DAY;
        let recent_ms: i64 = now_ms - 2 * MS_PER_DAY;

        // 1. Old settled thread (eligible for stubbing)
        let mut old_thread = StoredThread::new("t-old", "proj", old_ms);
        old_thread.title = "Old settled".to_owned();
        store.upsert_thread(&old_thread).expect("upsert old");

        // 2. Old ancestor thread referenced by a recent fork (MUST BE PROTECTED!)
        let mut anc_thread = StoredThread::new("t-ancestor", "proj", old_ms);
        anc_thread.title = "Fork ancestor".to_owned();
        store.upsert_thread(&anc_thread).expect("upsert ancestor");

        // 3. Recent forked child thread referencing `t-ancestor`
        let mut child_thread = StoredThread::new("t-recent-fork", "proj", recent_ms);
        child_thread.meta_blob =
            serde_json::to_vec(&json!({"forkedFrom": {"type": "run", "threadId": "t-ancestor"}}))
                .expect("meta");
        store.upsert_thread(&child_thread).expect("upsert child");

        for (tid, ts) in [
            ("t-old", old_ms),
            ("t-ancestor", old_ms),
            ("t-recent-fork", recent_ms),
        ] {
            let turn = Turn {
                turn_idx: 0,
                turn_id: format!("turn-{tid}"),
                thread_id: tid.to_owned(),
                status: TurnStatus::Completed,
                created_at_ms: ts,
                completed_at_ms: Some(ts + 500),
                items: vec![TurnItem {
                    id: format!("item-{tid}"),
                    turn_id: Some(format!("turn-{tid}")),
                    run_id: None,
                    ordinal: Some(0),
                    kind: TurnItemKind::AssistantMessage,
                    status: TurnItemStatus::Completed,
                    text: "hello world".to_owned(),
                    created_at_ms: ts,
                    updated_at_ms: ts + 500,
                    metadata_json: None,
                }],
            };
            store.commit_settled_turn(&turn, None).expect("commit turn");
        }

        // Write one old (>14d) cold output on the RECENT thread (proves cold expiry applies to ALL threads!)
        let mut big_item = json!({
            "id": "ti-big",
            "type": "dynamic_tool",
            "toolName": "read_file",
            "output": {"lines": vec!["long code line for compression"; 500]}
        });
        let extracted = tier_turn_item_payload(&mut big_item);
        assert_eq!(extracted.len(), 1);
        let old_day = ColdPackStore::utc_day_from_ms(old_ms);
        store
            .store_cold_fields("t-recent-fork", "ti-big", &old_day, old_ms, &extracted)
            .expect("store old cold field");

        // Before sweep: hydration succeeds losslessly.
        let mut hydrated_item = big_item.clone();
        assert_eq!(
            store
                .hydrate_turn_item("t-recent-fork", "ti-big", &mut hydrated_item)
                .expect("hydrate before sweep"),
            crate::turn_store::HydrateStatus::Hydrated { fields: 1 }
        );

        // Run 14-day retention sweep!
        let report =
            run_retention_sweep(&store, None, now_ms, 14, 1024 * 1024 * 1024).expect("sweep");
        assert_eq!(report.cold_files_removed, 1, "old daily pack unlinked");
        assert_eq!(report.threads_stubbed, 1, "only t-old stubbed");
        assert_eq!(report.stubbed_threads[0].0, "t-old");
        assert_eq!(report.stubbed_threads[0].1, 2, "generation bumped 1 -> 2");

        // t-old turns are gone, stub metadata preserved.
        assert!(
            store
                .read_turns_after("t-old", None)
                .expect("read old")
                .is_empty()
        );
        assert_eq!(
            store
                .get_thread("t-old")
                .expect("get old")
                .expect("stub exists")
                .status,
            "pruned_stub"
        );
        // t-ancestor and t-recent-fork STILL have their turns intact!
        assert_eq!(
            store
                .read_turns_after("t-ancestor", None)
                .expect("read ancestor")
                .len(),
            1
        );
        assert_eq!(
            store
                .read_turns_after("t-recent-fork", None)
                .expect("read child")
                .len(),
            1
        );

        // After sweep: cold pack was unlinked -> inline preview remains cleanly!
        let mut expired_item = big_item.clone();
        let status = store
            .hydrate_turn_item("t-recent-fork", "ti-big", &mut expired_item)
            .expect("hydrate after sweep");
        assert_eq!(status, crate::turn_store::HydrateStatus::InlineOnly);

        let _ = fs::remove_dir_all(&dir);
    }

    /// A legacy store that cannot be read defers stubbing: the failure never passes for "no
    /// blockers" or for a confirmed empty shell that would let a later import bring back
    /// expired history.
    #[test]
    fn retention_legacy_failed_read_defers_stubbing() {
        let uniq = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "conn-retention-failed-read-{}-{uniq}",
            std::process::id()
        ));
        let store = TurnStore::open(&dir.join("turns-v3.sqlite")).expect("open turn store");
        let now_ms: i64 = 1_797_500_000_000;
        store
            .upsert_thread(&StoredThread::new(
                "t-old",
                "proj",
                now_ms - 20 * MS_PER_DAY,
            ))
            .expect("upsert");
        let legacy = dir.join("engine.sqlite");
        fs::write(&legacy, b"not a database, synthetic bytes").expect("write legacy");

        assert!(run_retention_sweep(&store, Some(&legacy), now_ms, 14, u64::MAX).is_err());
        let thread = store.get_thread("t-old").expect("get").expect("thread");
        assert_ne!(
            thread.status, "pruned_stub",
            "nothing is stubbed on a failed read"
        );

        // No legacy store at all: the stub is made but never confirmed.
        fs::remove_file(&legacy).expect("remove legacy");
        let report =
            run_retention_sweep(&store, Some(&legacy), now_ms, 14, u64::MAX).expect("sweep");
        assert_eq!(report.threads_stubbed, 1);
        let confirmed: bool = Connection::open(store.path().expect("file-backed"))
            .expect("open")
            .query_row(
                "SELECT expiry_confirmed FROM threads WHERE thread_id = 't-old'",
                [],
                |r| r.get(0),
            )
            .expect("read");
        assert!(!confirmed);
        let _ = fs::remove_dir_all(&dir);
    }
}
