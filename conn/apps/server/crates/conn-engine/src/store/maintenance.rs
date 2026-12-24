//! The scheduled sweep's work on `engine.sqlite`: superseded events stranded behind the prune
//! cursor, the rows of expired settled threads, receipts older than the retention window, and
//! the free pages and B-tree slack those deletions leave. Every call is one bounded unit, so the
//! engine lets the store go between units and live commands get in (`Inner::maintenance_sweep`).

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use super::changes::{
    SUPERSEDED_PRUNE_BATCH, prune_cursor, prune_superseded_events, rewind_prune_cursor,
};
use super::lease::owns;
use super::read_thread::OPEN_REMOTE_TASK_SQL;
use super::{Draft, Store, StoreRead, StoreResult, err, parse};
use crate::shell::LIVE_RUN_STATUSES;

/// Events a thread cleanup keeps, as [`prune_superseded_events`] keeps them: receipts read
/// `run.created` (`accepted_first_message`, `created_run_status`), checkpoints read the other two.
const KEPT_EVENT_TYPES: &str = "'run.created','checkpoint-scope.created','checkpoint.captured'";

/// Whether an event stays in the log after a newer event replaced its row: one that writes no
/// row, or one of [`KEPT_EVENT_TYPES`]. The prune deletes every other superseded event, and the
/// offline compaction copies by the same rule.
pub(crate) fn outlives_its_row(event_type: &str) -> bool {
    super::schema::collection_of(event_type).is_none()
        || KEPT_EVENT_TYPES
            .split(',')
            .any(|kept| kept.trim_matches('\'') == event_type)
}

/// The condition under which event `e` stays when its thread's rows go, in the sweep and in the
/// offline compaction: [`KEPT_EVENT_TYPES`], and the thread's last `thread.deleted`. That one
/// ends a deleted thread's resume from any older cursor. Of an id created again it still proves
/// the id was deleted once (`thread_ever_deleted`), which the dispatch guard refuses.
pub(crate) fn kept_event_sql() -> String {
    format!(
        "(e.type IN ({KEPT_EVENT_TYPES}) OR (e.type = 'thread.deleted' AND NOT EXISTS (
           SELECT 1 FROM events later WHERE later.thread_id = e.thread_id
             AND later.seq > e.seq AND later.type = 'thread.deleted')))"
    )
}

/// The condition under which receipt `r` has expired at `?1` (milliseconds): it was recorded
/// (`created_ms`, not the sequence it answers) before then, its thread has no run that is not
/// over (a held queue, a run a stop receipt fences), and neither is the run its command created.
/// The sweep deletes these and the offline compaction leaves them out, so a retry of a pending
/// command always gets its answer and never makes a second run.
pub(crate) fn expired_receipt_sql() -> String {
    let live = live_run_statuses_sql();
    format!(
        "r.created_ms < ?1
         AND NOT (r.owner_kind = 'thread' AND EXISTS (
           SELECT 1 FROM entities o WHERE o.thread_id = r.owner_id AND o.kind = 'runs'
             AND o.body ->> '$.status' IN ({live})))
         AND NOT EXISTS (
           SELECT 1 FROM events e WHERE e.command_id = r.command_id
             AND e.type = 'run.created'
             AND EXISTS (SELECT 1 FROM entities o
               WHERE o.thread_id = e.thread_id AND o.kind = 'runs'
                 AND o.id = e.event ->> '$.payload.id'
                 AND o.body ->> '$.status' IN ({live})))"
    )
}

/// Old events one cleanup write deletes, so a long thread drains over several writes.
pub(crate) const CLEANUP_EVENT_BATCH: i64 = 4096;
/// Receipts one write deletes.
pub(crate) const RECEIPT_PRUNE_BATCH: i64 = 2000;
/// The most live bytes a sweep rewrites with `VACUUM` under the writer lock. A larger store
/// waits for a later sweep, after more of it has been deleted.
pub(crate) const VACUUM_MAX_LIVE_BYTES: u64 = 128 * 1024 * 1024;
/// `VACUUM` runs when free pages and B-tree slack reach this share of the file...
const VACUUM_MIN_SLACK_PERCENT: u64 = 25;
/// ...and at least this many bytes.
const VACUUM_MIN_SLACK_BYTES: u64 = 8 * 1024 * 1024;
/// Free pages one incremental vacuum step returns to the file system.
pub(crate) const INCREMENTAL_VACUUM_PAGES: u32 = 2048;
/// How long the WAL checkpoint waits for readers before it gives up until the next sweep.
const CHECKPOINT_WAIT: Duration = Duration::from_millis(200);
/// The writer connection's usual busy timeout (`rusqlite`'s default), restored after it.
const WRITER_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// What one scheduled sweep did to `engine.sqlite`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MaintenanceReport {
    /// Superseded events deleted, including ones stranded behind the prune cursor.
    pub events_pruned: usize,
    /// Expired settled threads whose history rows were deleted.
    pub threads_cleaned: usize,
    /// Their old events deleted.
    pub thread_events_deleted: usize,
    /// Receipts older than the retention window deleted.
    pub receipts_pruned: usize,
    /// The file was rewritten with `VACUUM`, which also turns on incremental vacuum.
    pub vacuumed: bool,
    /// Free pages returned to the file system by incremental vacuum.
    pub pages_released: u64,
    /// Space was left to reclaim that a later sweep takes back (too large, or runs active).
    pub reclaim_deferred: bool,
    /// The WAL was checkpointed and truncated.
    pub checkpointed: bool,
    /// `engine.sqlite` and its WAL, in bytes, before and after the sweep.
    pub bytes_before: u64,
    pub bytes_after: u64,
}

/// Page counts of the main database file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PageStats {
    pub page_size: u64,
    pub page_count: u64,
    pub freelist: u64,
    /// `2` is `INCREMENTAL`.
    pub auto_vacuum: i64,
}

impl PageStats {
    /// An upper bound of the bytes `VACUUM` copies: every page in use, slack included.
    pub(crate) fn used_upper_bytes(&self) -> u64 {
        self.page_count.saturating_sub(self.freelist) * self.page_size
    }

    pub(crate) fn file_bytes(&self) -> u64 {
        self.page_count * self.page_size
    }
}

/// What the reclaim step does with the store, from its page counts and the bytes its B-trees
/// really hold (`None` when the store is too large to measure in a sweep).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reclaim {
    /// Nothing worth reclaiming.
    Nothing,
    /// Rewrite the file: incremental vacuum is off, or slack is a large share of it.
    Vacuum,
    /// Return free pages to the file system, a bounded step at a time.
    Incremental,
    /// Worth reclaiming but unsafe now: too large to rewrite under the writer lock, or a run is
    /// open. A later sweep tries again.
    Defer,
}

pub(crate) fn plan_reclaim(stats: PageStats, used_bytes: Option<u64>, quiet: bool) -> Reclaim {
    let file = stats.file_bytes();
    let used = used_bytes.unwrap_or_else(|| stats.used_upper_bytes());
    let slack = file.saturating_sub(used);
    let fragmented =
        slack >= VACUUM_MIN_SLACK_BYTES && slack * 100 >= file * VACUUM_MIN_SLACK_PERCENT;
    let wants_vacuum = stats.auto_vacuum != 2 || fragmented;
    let safe = quiet && used_bytes.is_some_and(|used| used <= VACUUM_MAX_LIVE_BYTES);
    if wants_vacuum && safe {
        return Reclaim::Vacuum;
    }
    if stats.auto_vacuum == 2 && stats.freelist > 0 {
        return Reclaim::Incremental;
    }
    if (stats.auto_vacuum != 2 && stats.freelist > 0) || fragmented {
        return Reclaim::Defer;
    }
    Reclaim::Nothing
}

/// [`LIVE_RUN_STATUSES`] as an SQL list: a run in one of them is not over.
fn live_run_statuses_sql() -> String {
    LIVE_RUN_STATUSES
        .iter()
        .map(|s| format!("'{s}'"))
        .collect::<Vec<_>>()
        .join(",")
}

/// Effect statuses that are not settled yet (`outbox.rs`); `succeeded`, `failed` and
/// `cancelled` are settled.
const UNSETTLED_EFFECTS: &str = "'pending','running'";

/// Whether `thread_id` has work that must keep its rows: a run that is not over, an unsettled
/// effect, a push or attention delivery, a background item still going, or a task in a linked
/// environment that is not done there ([`OPEN_REMOTE_TASK_SQL`]).
pub(crate) fn has_open_work(conn: &Connection, thread_id: &str) -> StoreResult<bool> {
    let live = live_run_statuses_sql();
    conn.prepare_cached(&format!(
        "SELECT EXISTS(SELECT 1 FROM entities WHERE thread_id = ?1 AND kind = 'runs'
                AND body ->> '$.status' IN ({live}))
             OR EXISTS(SELECT 1 FROM entities WHERE thread_id = ?1 AND kind = 'turnItems'
                AND json_extract(body, '$.type') IN ('command_execution', 'dynamic_tool', 'subagent')
                AND json_extract(body, '$.status') IN ('pending', 'running', 'waiting'))
             OR EXISTS(SELECT 1 FROM entities e WHERE e.thread_id = ?1 AND {OPEN_REMOTE_TASK_SQL})
             OR EXISTS(SELECT 1 FROM effect_outbox WHERE thread_id = ?1
                AND status IN ({UNSETTLED_EFFECTS}))
             OR EXISTS(SELECT 1 FROM thread_push_outbox WHERE thread_id = ?1)
             OR EXISTS(SELECT 1 FROM attention_outbox WHERE thread_id = ?1)"
    ))
    .map_err(err)?
    .query_row([thread_id], |row| row.get(0))
    .map_err(err)
}

/// Whether a thread's record makes it expire: settled or archived, not pinned, and quiet since
/// before `cutoff_ms`.
pub(crate) fn expires(record: &Value, activity_at: &str, cutoff_ms: u64) -> bool {
    let set = |key: &str| record.get(key).is_some_and(|v| !v.is_null());
    let settled = record["settledOverride"] == "settled" || set("settledAt") || set("archivedAt");
    settled && is_quiet(record, activity_at, cutoff_ms)
}

/// Whether a thread is not pinned and has been quiet since before `cutoff_ms`, settled or not.
pub(crate) fn is_quiet(record: &Value, activity_at: &str, cutoff_ms: u64) -> bool {
    let pinned = record.get("pinnedAt").is_some_and(|v| !v.is_null());
    let quiet = conn_support::time::millis_from_iso(activity_at)
        .is_some_and(|at| at > 0 && (at as u64) < cutoff_ms);
    quiet && !pinned
}

/// The threads a record names as its lineage: parent, root, fork source and delegator.
pub(crate) fn lineage(record: &Value) -> impl Iterator<Item = &str> {
    [
        &record["lineage"]["parentThreadId"],
        &record["lineage"]["rootThreadId"],
        &record["forkedFrom"]["threadId"],
        &record["delegatedFrom"]["threadId"],
    ]
    .into_iter()
    .filter_map(Value::as_str)
    .filter(|id| !id.is_empty())
}

fn find(parent: &mut HashMap<String, String>, id: &str) -> String {
    let mut root = id.to_owned();
    while let Some(next) = parent.get(&root).filter(|next| **next != root) {
        root = next.clone();
    }
    let mut cur = id.to_owned();
    while let Some(next) = parent.get(&cur).cloned() {
        if next == root || next == cur {
            break;
        }
        parent.insert(cur, root.clone());
        cur = next;
    }
    root
}

fn union(parent: &mut HashMap<String, String>, a: &str, b: &str) {
    let (ra, rb) = (find(parent, a), find(parent, b));
    if ra != rb {
        parent.insert(ra, rb);
    }
}

/// `providerThreads` rows reduced to what names the provider conversation, merged with the ones
/// an earlier cleanup recorded. A cleanup that finds none keeps the earlier list.
pub(crate) fn merged_providers(earlier: Option<&str>, found: Vec<Value>) -> String {
    let mut merged: Vec<Value> = earlier
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    for provider in found {
        if !merged.iter().any(|known| known["id"] == provider["id"]) {
            merged.push(provider);
        }
    }
    Value::Array(merged).to_string()
}

/// One sweep's superseded-event pass ([`Store::sweep_superseded_window`] a window at a time):
/// it goes on to where the cursor catches up, starts over once, and ends where it catches up
/// again. The engine lets the store go between steps, so commits may move the cutoff.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SupersededPass {
    pub deleted: usize,
    pub revisited: bool,
    pub done: bool,
}

impl SupersededPass {
    /// One window, with the keep window `keep` sequences behind high water.
    pub(crate) fn step(mut self, store: &mut Store, keep: u64) -> StoreResult<Self> {
        let (deleted, caught_up, rewound) = store.sweep_superseded_window(!self.revisited, keep)?;
        self.deleted += deleted;
        self.revisited |= rewound;
        // A store too short to prune has nothing to revisit either.
        self.done = caught_up && (self.revisited || store.high_water() <= keep);
        Ok(self)
    }
}

/// Every live thread that may expire at `cutoff_ms`: its record [`expires`] and it has no
/// [`has_open_work`]. A thread is kept while any thread of its lineage (parent, root, fork
/// source, delegator, or a child of any of them) is kept, so kept or working threads never
/// lose the history they point at. The engine's sweep, the turn store's retention and the
/// offline compaction read this one rule.
pub(crate) fn expiring_threads(conn: &Connection, cutoff_ms: u64) -> StoreResult<Vec<String>> {
    let mut stmt = conn
        .prepare("SELECT id, activity_at, thread FROM threads WHERE deleted = 0")
        .map_err(err)?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(err)?;
    let mut parent: HashMap<String, String> = HashMap::new();
    let mut kept: Vec<String> = Vec::new();
    let mut expired: Vec<String> = Vec::new();
    for row in rows {
        let (id, activity_at, text) = row.map_err(err)?;
        let record: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        parent.entry(id.clone()).or_insert_with(|| id.clone());
        for other in lineage(&record) {
            parent
                .entry(other.to_owned())
                .or_insert_with(|| other.to_owned());
            union(&mut parent, &id, other);
        }
        if record.is_object()
            && expires(&record, &activity_at, cutoff_ms)
            && !has_open_work(conn, &id)?
        {
            expired.push(id);
        } else {
            kept.push(id);
        }
    }
    drop(stmt);
    let kept_groups: HashSet<String> = kept.iter().map(|id| find(&mut parent, id)).collect();
    Ok(expired
        .into_iter()
        .filter(|id| !kept_groups.contains(&find(&mut parent, id)))
        .collect())
}

impl Store {
    /// Sets `PRAGMA auto_vacuum = INCREMENTAL` on a store that has no pages yet, so a new
    /// `engine.sqlite` can give pages back from the start. An existing one changes on its
    /// first [`Reclaim::Vacuum`]; the pragma is not even run there, because on a store that has
    /// it already it takes the write lock.
    pub(crate) fn prefer_incremental_vacuum(conn: &Connection) -> StoreResult<()> {
        let pages: i64 = conn
            .query_row("PRAGMA page_count", [], |row| row.get(0))
            .map_err(err)?;
        if pages > 0 {
            return Ok(());
        }
        conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL;")
            .map_err(err)
    }

    /// One window of the superseded-event pass, in its own write, with the keep window
    /// `keep` sequences behind high water. With `revisit`, a pass that has caught up starts over
    /// in the same write, so no commit can move the cutoff between the two: rows that were
    /// current when the cursor passed them, and were superseded since, are deleted on the new
    /// pass. Returns the rows deleted, whether the pass has caught up, and whether it started
    /// over.
    pub(crate) fn sweep_superseded_window(
        &mut self,
        revisit: bool,
        keep: u64,
    ) -> StoreResult<(usize, bool, bool)> {
        let Some(cutoff) = self
            .high_water()
            .checked_sub(keep)
            .filter(|cutoff| *cutoff > 0)
        else {
            return Ok((0, true, false));
        };
        let tx = self.tx()?;
        let deleted = prune_superseded_events(&tx.tx, cutoff, SUPERSEDED_PRUNE_BATCH)?;
        let mut caught_up = prune_cursor(&tx.tx)? >= cutoff;
        let rewound = revisit && caught_up;
        if rewound {
            rewind_prune_cursor(&tx.tx)?;
            caught_up = false;
        }
        tx.commit(None)?;
        Ok((deleted, caught_up, rewound))
    }

    /// Expired settled threads whose rows a cleanup may delete and that still have some, at
    /// most `limit` ([`expiring_threads`]).
    pub(crate) fn expired_threads(&self, cutoff_ms: u64, limit: usize) -> StoreResult<Vec<String>> {
        let mut out = Vec::new();
        for id in expiring_threads(&self.conn, cutoff_ms)? {
            if out.len() >= limit {
                break;
            }
            if needs_cleanup(&self.conn, &id)? {
                out.push(id);
            }
        }
        Ok(out)
    }

    /// Deletes an expired thread's history rows in one write and leaves its record, a
    /// `thread.created` boundary, and the `legacy_cleanup` evidence: the sequence of that
    /// boundary, the highest run ordinal it had (so `run:<thread>:1` is never handed out again)
    /// and the provider conversations it used. The boundary is a change after every cursor a
    /// client holds, and a `thread.created` of a thread that exists, so a resume from any of
    /// them gets a fresh snapshot rather than rows the store no longer has. Old events go in
    /// [`Self::drain_cleaned_events`]. Returns whether the thread was cleaned.
    pub(crate) fn clean_expired_thread(
        &mut self,
        thread_id: &str,
        cutoff_ms: u64,
        now_ms: u64,
    ) -> StoreResult<bool> {
        let mut tx = self.tx()?;
        let row: Option<(String, String)> = tx
            .tx
            .query_row(
                "SELECT activity_at, thread FROM threads WHERE id = ?1 AND deleted = 0",
                [thread_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(err)?;
        let Some((activity_at, text)) = row else {
            return Ok(false);
        };
        let record = parse(text)?;
        if !expires(&record, &activity_at, cutoff_ms)
            || has_open_work(&tx.tx, thread_id)?
            || !needs_cleanup(&tx.tx, thread_id)?
        {
            return Ok(false);
        }
        let run_ordinal: i64 = tx
            .tx
            .query_row(
                "SELECT COALESCE(MAX(ordinal), 0) FROM entities WHERE thread_id = ?1 AND kind = 'runs'",
                [thread_id],
                |row| row.get(0),
            )
            .map_err(err)?;
        let providers: Vec<Value> = tx
            .entities(thread_id, "providerThreads")?
            .into_iter()
            .map(|p| {
                json!({"id": p["id"], "providerInstanceId": p["providerInstanceId"],
                    "nativeThreadRef": p["nativeThreadRef"]})
            })
            .collect();
        let earlier: Option<String> = tx
            .tx
            .query_row(
                "SELECT providers FROM legacy_cleanup WHERE thread_id = ?1",
                [thread_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(err)?;
        for sql in [
            "DELETE FROM message_search WHERE rowid IN (SELECT id FROM message_keys WHERE thread_id = ?1)",
            "DELETE FROM message_keys WHERE thread_id = ?1",
            "DELETE FROM turn_item_positions WHERE thread_id = ?1",
            "DELETE FROM mcp_app_model_context WHERE thread_id = ?1",
            // `history_delete` takes each row's `history_rows` descriptor with it.
            "DELETE FROM entities WHERE thread_id = ?1",
        ] {
            tx.tx.execute(sql, [thread_id]).map_err(err)?;
        }
        let boundary =
            tx.append(Draft::new(thread_id, "thread.created", record).payload_instance())?;
        tx.tx
            .execute(
                "INSERT INTO legacy_cleanup (thread_id, cleaned_ms, through_seq, run_ordinal, providers)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(thread_id) DO UPDATE SET
                   cleaned_ms = excluded.cleaned_ms,
                   through_seq = MAX(legacy_cleanup.through_seq, excluded.through_seq),
                   run_ordinal = MAX(legacy_cleanup.run_ordinal, excluded.run_ordinal),
                   providers = excluded.providers",
                params![
                    thread_id,
                    now_ms as i64,
                    boundary as i64,
                    run_ordinal,
                    merged_providers(earlier.as_deref(), providers),
                ],
            )
            .map_err(err)?;
        tx.commit(None)?;
        Ok(true)
    }

    /// Deletes up to [`CLEANUP_EVENT_BATCH`] events of cleaned threads from before their
    /// boundary, in one write. Returns how many went; fewer than the batch means none are left.
    pub(crate) fn drain_cleaned_events(&mut self) -> StoreResult<usize> {
        let kept = kept_event_sql();
        let tx = self.tx()?;
        let deleted = tx
            .tx
            .prepare_cached(&format!(
                "DELETE FROM events WHERE seq IN (
                   SELECT e.seq FROM legacy_cleanup c
                   JOIN events e ON e.thread_id = c.thread_id AND e.seq < c.through_seq
                   WHERE NOT {kept}
                   LIMIT ?1)"
            ))
            .map_err(err)?
            .execute([CLEANUP_EVENT_BATCH])
            .map_err(err)?;
        tx.commit(None)?;
        Ok(deleted)
    }

    /// Deletes up to [`RECEIPT_PRUNE_BATCH`] receipts that expired at `cutoff_ms`
    /// ([`expired_receipt_sql`]), in one write.
    pub(crate) fn prune_receipts_before(&mut self, cutoff_ms: u64) -> StoreResult<usize> {
        let expired = expired_receipt_sql();
        let tx = self.tx()?;
        let deleted = tx
            .tx
            .prepare_cached(&format!(
                "DELETE FROM receipts WHERE command_id IN (
                   SELECT r.command_id FROM receipts r
                   WHERE {expired}
                   ORDER BY r.created_ms LIMIT ?2)"
            ))
            .map_err(err)?
            .execute(params![cutoff_ms as i64, RECEIPT_PRUNE_BATCH])
            .map_err(err)?;
        tx.commit(None)?;
        Ok(deleted)
    }

    /// The bytes of `engine.sqlite` and its WAL on disk.
    pub(crate) fn disk_bytes(&self) -> u64 {
        let Some(path) = self.conn.path().filter(|p| !p.is_empty()) else {
            return 0;
        };
        let size = |p: &str| std::fs::metadata(p).map_or(0, |m| m.len());
        size(path).saturating_add(size(&format!("{path}-wal")))
    }

    /// Page counts of the main database file.
    pub(crate) fn page_stats(&self) -> StoreResult<PageStats> {
        page_stats(&self.conn)
    }

    /// Whether any run in the store is not over: a `VACUUM` waits for a quiet store.
    pub(crate) fn has_open_runs(&self) -> StoreResult<bool> {
        let live = live_run_statuses_sql();
        self.conn
            .query_row(
                &format!(
                    "SELECT EXISTS(SELECT 1 FROM history_rows WHERE kind = 'runs'
                       AND descriptor ->> '$.status' IN ({live}))"
                ),
                [],
                |row| row.get(0),
            )
            .map_err(err)
    }

    /// Rewrites the file compactly and turns on incremental vacuum. Callers check
    /// [`plan_reclaim`] first: it holds the writer lock for as long as it copies.
    pub(crate) fn vacuum(&mut self) -> StoreResult<()> {
        if !owns(&self.conn, self.owner())? {
            return Err(super::NOT_OWNER.into());
        }
        self.conn
            .execute_batch("PRAGMA auto_vacuum = INCREMENTAL; VACUUM;")
            .map_err(err)
    }

    /// Returns up to `pages` free pages to the file system. Returns how many went.
    pub(crate) fn incremental_vacuum(&mut self, pages: u32) -> StoreResult<u64> {
        if !owns(&self.conn, self.owner())? {
            return Err(super::NOT_OWNER.into());
        }
        let before = page_stats(&self.conn)?.freelist;
        let mut stmt = self
            .conn
            .prepare(&format!("PRAGMA incremental_vacuum({})", pages.max(1)))
            .map_err(err)?;
        let mut rows = stmt.query([]).map_err(err)?;
        while rows.next().map_err(err)?.is_some() {}
        drop(rows);
        drop(stmt);
        let after = page_stats(&self.conn)?.freelist;
        Ok(before.saturating_sub(after))
    }

    /// `wal_checkpoint(TRUNCATE)` that waits at most [`CHECKPOINT_WAIT`] for readers, so it never
    /// holds the writer lock for long. Returns whether the WAL was emptied.
    pub(crate) fn checkpoint_truncate(&mut self) -> StoreResult<bool> {
        self.conn.busy_timeout(CHECKPOINT_WAIT).map_err(err)?;
        let result = self
            .conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                row.get::<_, i64>(0)
            })
            .map_err(err);
        self.conn.busy_timeout(WRITER_BUSY_TIMEOUT).map_err(err)?;
        Ok(result? == 0)
    }
}

impl StoreRead<'_> {
    /// The bytes the store's B-trees hold, slack left out (`dbstat`), when the file is small
    /// enough to measure in a sweep: `None` above four times [`VACUUM_MAX_LIVE_BYTES`] in use.
    /// Reads on a pooled reader, so the writer never waits for it.
    pub(crate) fn btree_used_bytes(&self) -> StoreResult<Option<u64>> {
        let stats = page_stats(self.conn)?;
        if stats.used_upper_bytes() > 4 * VACUUM_MAX_LIVE_BYTES {
            return Ok(None);
        }
        let used: i64 = self
            .conn
            .query_row(
                "SELECT COALESCE(SUM(pgsize - unused), 0) FROM dbstat WHERE aggregate = TRUE",
                [],
                |row| row.get(0),
            )
            .map_err(err)?;
        Ok(Some(used.max(0) as u64))
    }
}

/// Whether a thread has rows a cleanup would delete: history rows, events from before its
/// last boundary, events after it, or no boundary yet.
pub(crate) fn needs_cleanup(conn: &Connection, thread_id: &str) -> StoreResult<bool> {
    let through: Option<i64> = conn
        .prepare_cached("SELECT through_seq FROM legacy_cleanup WHERE thread_id = ?1")
        .map_err(err)?
        .query_row([thread_id], |row| row.get(0))
        .optional()
        .map_err(err)?;
    let Some(through) = through else {
        return Ok(true);
    };
    let kept = kept_event_sql();
    conn.prepare_cached(&format!(
        "SELECT EXISTS(SELECT 1 FROM entities WHERE thread_id = ?1)
             OR EXISTS(SELECT 1 FROM events WHERE thread_id = ?1 AND seq > ?2)
             OR EXISTS(SELECT 1 FROM events e WHERE e.thread_id = ?1 AND e.seq < ?2
                AND NOT {kept})"
    ))
    .map_err(err)?
    .query_row(params![thread_id, through], |row| row.get(0))
    .map_err(err)
}

fn page_stats(conn: &Connection) -> StoreResult<PageStats> {
    let get = |pragma: &str| -> StoreResult<i64> {
        conn.query_row(&format!("PRAGMA {pragma}"), [], |row| row.get(0))
            .map_err(err)
    };
    Ok(PageStats {
        page_size: get("page_size")?.max(0) as u64,
        page_count: get("page_count")?.max(0) as u64,
        freelist: get("freelist_count")?.max(0) as u64,
        auto_vacuum: get("auto_vacuum")?,
    })
}
