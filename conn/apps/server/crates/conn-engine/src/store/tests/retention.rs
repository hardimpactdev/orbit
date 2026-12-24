//! The scheduled sweep's store steps (`store/maintenance.rs`): superseded events the prune cursor
//! passed while they were current, expired threads' rows and their evidence, old receipts, and
//! the space all of it leaves.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use super::super::changes::{prune_cursor, prune_superseded_events, rewind_prune_cursor};
use super::super::maintenance::{PageStats, Reclaim, plan_reclaim};
use super::*;

const T0: u64 = 1_797_500_000_000;
const DAY: u64 = 86_400_000;

struct Dir(std::path::PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "conn-engine-retention-{}-{name}-{}",
            std::process::id(),
            conn_support::uuid_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn db(&self) -> std::path::PathBuf {
        self.0.join("engine.sqlite")
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open(dir: &Dir, clock: &Arc<crate::ManualClock>) -> Store {
    let mut store = Store::open(&dir.db()).unwrap();
    store.set_clock(clock.clone());
    store
}

fn append(store: &mut Store, drafts: Vec<Draft>) -> Vec<u64> {
    let mut tx = store.tx().unwrap();
    let seqs = drafts.into_iter().map(|d| tx.append(d).unwrap()).collect();
    tx.commit(None).unwrap();
    seqs
}

fn has_event(store: &Store, seq: u64) -> bool {
    store
        .conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM events WHERE seq = ?1)",
            [seq as i64],
            |row| row.get(0),
        )
        .unwrap()
}

fn count(store: &Store, sql: &str, thread: &str) -> i64 {
    store
        .conn
        .query_row(sql, [thread], |row| row.get(0))
        .unwrap()
}

fn item(output: &str) -> Value {
    json!({"id": "i1", "type": "command_execution", "status": "completed", "output": output})
}

/// A settled thread with one completed run, its message, item and provider conversation.
fn settled_thread(store: &mut Store, thread: &str, run: u64, provider: &str) {
    let run_id = format!("run:{thread}:{run}");
    append(
        store,
        vec![
            Draft::new(
                thread,
                "thread.created",
                json!({"id": thread, "projectId": "p", "title": "T",
                    "settledAt": "2026-12-01T00:00:00.000Z",
                    "createdAt": "2026-12-01T00:00:00.000Z",
                    "updatedAt": "2026-12-01T00:00:00.000Z"}),
            ),
            Draft::new(
                thread,
                "run.created",
                json!({"id": run_id, "status": "completed", "ordinal": run}),
            )
            .command(Some(format!("dispatch-{thread}-{run}").as_str())),
            Draft::new(
                thread,
                "message.updated",
                json!({"id": format!("m-{thread}-{run}"), "role": "user",
                    "text": "searchable words", "streaming": false}),
            ),
            Draft::new(thread, "turn-item.updated", item("v1")),
            Draft::new(
                thread,
                "provider-thread.updated",
                json!({"id": provider, "providerInstanceId": "claudeAgent",
                    "nativeThreadRef": {"nativeId": format!("native-{provider}")}}),
            ),
        ],
    );
}

/// A row that was current when a pass went by is superseded later. The pass that went by never
/// comes back to it; the sweep starts a new pass once the cursor has caught up, which deletes it
/// and moves `events_pruned_through`, so a resume from before it gets a snapshot.
#[test]
fn retention_revisit_deletes_events_superseded_after_the_cursor_passed() {
    let dir = Dir::new("revisit");
    let clock = Arc::new(crate::ManualClock::at(T0));
    let mut store = open(&dir, &clock);
    let first = append(
        &mut store,
        vec![Draft::new("t1", "turn-item.updated", item("v1"))],
    )[0];
    assert_eq!(
        prune_superseded_events(&store.conn, first, 1024).unwrap(),
        0
    );
    assert_eq!(
        prune_cursor(&store.conn).unwrap(),
        first,
        "the pass caught up"
    );

    let second = append(
        &mut store,
        vec![Draft::new("t1", "turn-item.updated", item("v2"))],
    )[0];
    // The cursor stays past the stranded row: a plain pass deletes nothing.
    assert_eq!(
        prune_superseded_events(&store.conn, first, 1024).unwrap(),
        0
    );
    assert!(has_event(&store, first), "stranded behind the cursor");

    assert!(rewind_prune_cursor(&store.conn, first).unwrap());
    assert_eq!(
        prune_superseded_events(&store.conn, first, 1024).unwrap(),
        1
    );
    assert!(!has_event(&store, first), "the revisit deletes it");
    assert!(has_event(&store, second), "the current row's event stays");
    assert!(store.reader().events_pruned_through().unwrap() >= first);
    // A pass that has not caught up is never restarted.
    let third = append(
        &mut store,
        vec![Draft::new("t1", "turn-item.updated", item("v3"))],
    )[0];
    assert!(!rewind_prune_cursor(&store.conn, third).unwrap());
}

/// An expired settled thread loses its history rows in one write that also appends a
/// `thread.created` boundary, so a client at the old high water is reset rather than told
/// nothing changed, and a resume from any earlier cursor gets a snapshot. The evidence keeps
/// the run ordinal, so the next run is not `run:<thread>:1` again, and a repeat cleanup that
/// finds no provider conversation keeps the ones recorded before.
#[test]
fn retention_legacy_cleanup_resets_cursors_and_keeps_its_evidence() {
    let dir = Dir::new("legacy-cleanup");
    let clock = Arc::new(crate::ManualClock::at(T0));
    let mut store = open(&dir, &clock);
    settled_thread(&mut store, "t1", 1, "pt-1");
    settled_thread(&mut store, "kept", 1, "pt-kept");
    // A thread with a held queue keeps everything.
    append(
        &mut store,
        vec![Draft::new(
            "kept",
            "run.created",
            json!({"id": "run:kept:2", "status": "queued", "ordinal": 2}),
        )],
    );
    let high = store.high_water();
    clock.advance(Duration::from_millis(20 * DAY));
    let cutoff = T0 + 6 * DAY;
    assert_eq!(store.expired_threads(cutoff, 64).unwrap(), ["t1"]);
    assert!(
        store
            .clean_expired_thread("t1", cutoff, T0 + 20 * DAY)
            .unwrap()
    );

    assert_eq!(
        count(
            &store,
            "SELECT COUNT(*) FROM entities WHERE thread_id = ?1",
            "t1"
        ),
        0
    );
    assert_eq!(
        count(
            &store,
            "SELECT COUNT(*) FROM history_rows WHERE thread_id = ?1",
            "t1"
        ),
        0
    );
    assert_eq!(
        count(
            &store,
            "SELECT COUNT(*) FROM message_keys WHERE thread_id = ?1",
            "t1"
        ),
        0
    );
    assert!(
        count(
            &store,
            "SELECT COUNT(*) FROM entities WHERE thread_id = ?1",
            "kept"
        ) > 0
    );
    {
        let reader = store.reader();
        assert!(reader.thread_exists("t1").unwrap(), "the record stays");
        assert!(
            reader.high_water() > high,
            "the cleanup is a change after the old high water"
        );
        assert!(reader.thread_changes_need_reset("t1", high).unwrap());
        assert!(
            reader
                .thread_replay_stats("t1", high, 129)
                .unwrap()
                .has_create
        );
        assert!(reader.thread_replay_stats("t1", 0, 129).unwrap().has_create);
    }

    // Old events go in bounded writes; `run.created` stays for the receipt checks.
    assert!(store.drain_cleaned_events().unwrap() > 0);
    assert_eq!(store.drain_cleaned_events().unwrap(), 0);
    let left: Vec<String> = {
        let mut stmt = store
            .conn
            .prepare("SELECT type FROM events WHERE thread_id = 't1' ORDER BY seq")
            .unwrap();
        stmt.query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(left, ["run.created", "thread.created"]);

    let tx = store.tx().unwrap();
    assert_eq!(
        tx.next_run_ordinal("t1").unwrap(),
        2,
        "run:t1:1 is never reused"
    );
    drop(tx);
    assert!(
        store.expired_threads(cutoff, 64).unwrap().is_empty(),
        "nothing left to clean"
    );

    // The thread works again, with no provider conversation this time, and expires again.
    append(
        &mut store,
        vec![Draft::new(
            "t1",
            "run.created",
            json!({"id": "run:t1:2", "status": "completed", "ordinal": 2}),
        )],
    );
    clock.advance(Duration::from_millis(20 * DAY));
    let cutoff = T0 + 26 * DAY;
    assert!(
        store
            .clean_expired_thread("t1", cutoff, T0 + 40 * DAY)
            .unwrap()
    );
    let (ordinal, providers): (i64, String) = store
        .conn
        .query_row(
            "SELECT run_ordinal, providers FROM legacy_cleanup WHERE thread_id = 't1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(ordinal, 2);
    let providers: Value = serde_json::from_str(&providers).unwrap();
    assert_eq!(providers[0]["id"], "pt-1", "{providers}");
    assert_eq!(providers.as_array().unwrap().len(), 1);
}

/// Receipts older than the window go, except those whose thread has a run that is not over
/// (a held queue past the cutoff) and those whose command made such a run, so their retries
/// still get the answer instead of a second run.
#[test]
fn retention_legacy_receipts_expire_unless_their_run_is_pending() {
    let dir = Dir::new("legacy-receipts");
    let clock = Arc::new(crate::ManualClock::at(T0));
    let mut store = open(&dir, &clock);
    let receipt = |store: &mut Store, thread: &str, command: &str, run: Value| {
        let mut tx = store.tx().unwrap();
        tx.append(Draft::new(thread, "run.created", run).command(Some(command)))
            .unwrap();
        tx.commit(Some(&ReceiptKey {
            command_id: command,
            command_type: "message.dispatch",
            owner: ReceiptOwner::Thread(thread),
        }))
        .unwrap();
    };
    receipt(
        &mut store,
        "done",
        "c-done",
        json!({"id": "run:done:1", "status": "completed", "ordinal": 1}),
    );
    receipt(
        &mut store,
        "held",
        "c-held",
        json!({"id": "run:held:1", "status": "queued", "ordinal": 1}),
    );
    clock.advance(Duration::from_millis(20 * DAY));
    receipt(
        &mut store,
        "done",
        "c-new",
        json!({"id": "run:done:2", "status": "completed", "ordinal": 2}),
    );
    let through = store.sequence_before(T0 + 6 * DAY).unwrap();
    assert!(through > 0 && through < store.high_water());
    assert_eq!(store.prune_receipts_through(through).unwrap(), 1);
    assert!(store.receipt("c-done").unwrap().is_none(), "expired");
    assert!(store.receipt("c-held").unwrap().is_some(), "its run waits");
    assert!(
        store.receipt("c-new").unwrap().is_some(),
        "inside the window"
    );
}

/// The reclaim plan: rewrite only a quiet store small enough to copy under the writer lock;
/// otherwise give free pages back a step at a time, or wait for a later sweep.
#[test]
fn retention_reclaim_plan_defers_what_is_unsafe_now() {
    let stats = |auto_vacuum, page_count, freelist| PageStats {
        page_size: 4096,
        page_count,
        freelist,
        auto_vacuum,
    };
    let small = Some(4 * 1024 * 1024);
    assert_eq!(
        plan_reclaim(stats(0, 10_000, 5_000), small, true),
        Reclaim::Vacuum
    );
    assert_eq!(
        plan_reclaim(stats(0, 10_000, 5_000), small, false),
        Reclaim::Defer
    );
    assert_eq!(
        plan_reclaim(stats(0, 10_000, 5_000), None, true),
        Reclaim::Defer
    );
    assert_eq!(
        plan_reclaim(stats(2, 10_000, 5_000), small, false),
        Reclaim::Incremental
    );
    assert_eq!(
        plan_reclaim(stats(2, 10_000, 0), Some(40_000_000), true),
        Reclaim::Nothing
    );
    // Slack inside the B-trees, with no free page to give back, waits for a quiet store.
    assert_eq!(
        plan_reclaim(stats(2, 10_000, 0), small, false),
        Reclaim::Defer
    );
    assert_eq!(
        plan_reclaim(stats(2, 10_000, 0), small, true),
        Reclaim::Vacuum
    );
}

/// A store made before incremental vacuum, grown and then pruned: the sweep's rewrite turns
/// incremental vacuum on and shrinks the file on disk, and later deletions go back to the file
/// system a step at a time. The current rows, the receipt and the replay boundary stay.
#[test]
fn retention_reclaim_shrinks_the_file_and_keeps_replay_and_retries() {
    let dir = Dir::new("reclaim");
    {
        let conn = rusqlite::Connection::open(dir.db()).unwrap();
        conn.execute_batch("PRAGMA auto_vacuum = NONE; CREATE TABLE early (x);")
            .unwrap();
    }
    let clock = Arc::new(crate::ManualClock::at(T0));
    let mut store = open(&dir, &clock);
    assert_eq!(store.page_stats().unwrap().auto_vacuum, 0);
    let big = |n: usize| item(&format!("{n}{}", "x".repeat(64 * 1024)));
    let mut tx = store.tx().unwrap();
    for n in 0..200 {
        tx.append(Draft::new("t1", "turn-item.updated", big(n)))
            .unwrap();
    }
    tx.commit(Some(&ReceiptKey {
        command_id: "c-keep",
        command_type: "message.dispatch",
        owner: ReceiptOwner::Thread("t1"),
    }))
    .unwrap();
    let high = store.high_water();
    assert!(store.checkpoint_truncate().unwrap());
    let grown = store.disk_bytes();
    assert_eq!(
        prune_superseded_events(&store.conn, high, 1024).unwrap(),
        199
    );
    let pruned = store.page_stats().unwrap();
    assert!(pruned.freelist * pruned.page_size > grown / 2, "{pruned:?}");

    let used = store.reader().btree_used_bytes().unwrap();
    assert_eq!(
        plan_reclaim(pruned, used, !store.has_open_runs().unwrap()),
        Reclaim::Vacuum
    );
    store.vacuum().unwrap();
    assert!(store.checkpoint_truncate().unwrap());
    let vacuumed = store.page_stats().unwrap();
    assert_eq!(vacuumed.auto_vacuum, 2, "incremental vacuum is on");
    assert_eq!(vacuumed.freelist, 0);
    assert!(
        vacuumed.page_count * 4 < pruned.page_count,
        "{vacuumed:?} {pruned:?}"
    );
    assert!(store.disk_bytes() * 4 < grown, "the file shrank on disk");
    assert!(
        store.receipt("c-keep").unwrap().is_some(),
        "the retry keeps its answer"
    );
    assert!(has_event(&store, high), "the current row's event stays");
    assert!(store.reader().events_pruned_through().unwrap() >= high - 1);

    // Later deletions go back a step at a time, with no rewrite.
    let mut tx = store.tx().unwrap();
    for n in 0..100 {
        tx.append(Draft::new("t2", "turn-item.updated", big(n)))
            .unwrap();
    }
    tx.commit(None).unwrap();
    let before = store.page_stats().unwrap().page_count;
    let last = store.high_water();
    assert_eq!(
        prune_superseded_events(&store.conn, last, 1024).unwrap(),
        99
    );
    let stats = store.page_stats().unwrap();
    assert_eq!(plan_reclaim(stats, None, false), Reclaim::Incremental);
    let mut released = 0;
    while store.page_stats().unwrap().freelist > 0 {
        released += store.incremental_vacuum(2048).unwrap();
    }
    assert!(released > 0);
    assert!(store.page_stats().unwrap().page_count < before);
    assert!(has_event(&store, last));
}
