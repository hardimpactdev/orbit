//! Plan 227, 2D-7: legacy `thread_push_outbox` rows outlive the removed title upload.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use conn_proto::{Turn, TurnItem, TurnItemKind, TurnItemStatus, TurnStatus};
use serde_json::{Value, json};

use crate::clock::{Clock, ManualClock};
use crate::store::{Draft, Store};
use crate::turn_store::{StoredThread, TurnStore};

const T0: u64 = 1_795_000_000_000;
const DAY_MS: u64 = 24 * 60 * 60 * 1_000;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let dir =
            std::env::temp_dir().join(format!("conn-legacy-outbox-{}", conn_support::uuid_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn iso(ms: u64) -> String {
    conn_support::time::iso_from_ms(ms)
}

fn open(path: &Path, clock: &Arc<ManualClock>) -> Store {
    let mut store = Store::open(path).unwrap();
    store.set_clock(clock.clone());
    store
}

fn append(store: &mut Store, thread_id: &'static str, kind: &'static str, payload: Value) {
    let mut tx = store.tx().unwrap();
    tx.append(Draft::new(thread_id, kind, payload)).unwrap();
    tx.commit(None).unwrap();
}

fn thread_json(id: &str, title: &str) -> Value {
    json!({
        "id": id,
        "projectId": "p",
        "title": title,
        "lineage": {"parentThreadId": null, "relationshipToParent": null, "rootThreadId": id},
        "createdAt": iso(T0),
        "archivedAt": null,
        "deletedAt": null,
        "lastVisitedAt": null,
    })
}

fn run(store: &mut Store, clock: &ManualClock, thread_id: &'static str, id: &str, status: &str) {
    clock.advance(Duration::from_secs(1));
    let at = iso(clock.now_millis());
    let done = matches!(status, "completed" | "failed" | "cancelled");
    append(
        store,
        thread_id,
        "run.updated",
        json!({
            "id": id, "ordinal": 1, "status": status,
            "requestedAt": at, "startedAt": at,
            "completedAt": if done { json!(at) } else { Value::Null },
        }),
    );
}

/// Every outbox row and the table's schema, column by column as SQL text.
fn raw_outbox(path: &Path) -> Vec<String> {
    let conn = rusqlite::Connection::open(path).unwrap();
    let mut rows = Vec::new();
    for sql in [
        "SELECT 'row|' || quote(thread_id) || '|' || quote(title) || '|' ||
           quote(next_attempt_ms) || '|' || quote(attempts) FROM thread_push_outbox
           ORDER BY thread_id",
        "SELECT 'schema|' || type || '|' || name || '|' || COALESCE(sql, '') FROM sqlite_master
           WHERE tbl_name = 'thread_push_outbox' ORDER BY type, name",
    ] {
        let mut stmt = conn.prepare(sql).unwrap();
        rows.extend(
            stmt.query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap(),
        );
    }
    rows
}

/// An old settled thread with one finished turn in `store`.
fn settled_thread(store: &TurnStore, id: &str, at_ms: i64) {
    store
        .upsert_thread(&StoredThread::new(id, "p", at_ms))
        .unwrap();
    let turn = Turn {
        turn_idx: 0,
        turn_id: format!("turn-{id}"),
        thread_id: id.to_owned(),
        status: TurnStatus::Completed,
        created_at_ms: at_ms,
        completed_at_ms: Some(at_ms + 500),
        items: vec![TurnItem {
            id: format!("item-{id}"),
            turn_id: Some(format!("turn-{id}")),
            run_id: None,
            ordinal: Some(0),
            kind: TurnItemKind::AssistantMessage,
            status: TurnItemStatus::Completed,
            text: "hello".to_owned(),
            created_at_ms: at_ms,
            updated_at_ms: at_ms + 500,
            metadata_json: None,
        }],
    };
    store.commit_settled_turn(&turn, None).unwrap();
}

/// A store an older release left with pending title uploads. The thread they name runs, is
/// renamed, archived and deleted, the store reopens, the retention sweep and the offline
/// compaction run over it. Every row stays byte for byte, the table and its index stay, no row
/// is added, and the sweep still protects the thread a row names.
#[test]
fn legacy_thread_push_outbox_rows_survive_open_and_retention_without_uploads() {
    let dir = TempDir::new();
    let path = dir.0.join("engine.sqlite");
    let clock = Arc::new(ManualClock::at(T0));
    let mut store = open(&path, &clock);

    // Rows "an older release" left: one for a thread this store holds, one for a thread it lost.
    store
        .raw()
        .execute_batch(
            "INSERT INTO thread_push_outbox (thread_id, title, next_attempt_ms, attempts) VALUES
             ('legacy', 'Old title', 1795000000500, 3),
             ('gone', 'Lost thread', 0, 0);",
        )
        .unwrap();
    let before = raw_outbox(&path);
    assert_eq!(
        before,
        [
            "row|'gone'|'Lost thread'|0|0",
            "row|'legacy'|'Old title'|1795000000500|3",
            "schema|index|thread_push_outbox_due|CREATE INDEX thread_push_outbox_due ON \
             thread_push_outbox(next_attempt_ms)",
            "schema|table|thread_push_outbox|CREATE TABLE thread_push_outbox (\n  thread_id       \
             TEXT PRIMARY KEY,\n  title           TEXT NOT NULL,\n  next_attempt_ms INTEGER \
             NOT NULL,\n  attempts        INTEGER NOT NULL DEFAULT 0\n) WITHOUT ROWID",
        ]
    );

    // The lifecycle that once refreshed titles or enqueued uploads now writes nothing here.
    let mut legacy = thread_json("legacy", "New thread");
    append(&mut store, "legacy", "thread.created", legacy.clone());
    append(
        &mut store,
        "fresh",
        "thread.created",
        thread_json("fresh", "Fresh"),
    );
    run(&mut store, &clock, "legacy", "r1", "running");
    run(&mut store, &clock, "fresh", "r2", "completed");
    for change in [
        json!({"title": "Renamed"}),
        json!({"archivedAt": iso(T0 + 10_000)}),
        json!({"archivedAt": null, "title": "Back again"}),
    ] {
        for (key, value) in change.as_object().unwrap() {
            legacy[key] = value.clone();
        }
        append(&mut store, "legacy", "thread.updated", legacy.clone());
        assert_eq!(raw_outbox(&path), before, "after {change}");
    }
    run(&mut store, &clock, "legacy", "r1", "completed");
    append(
        &mut store,
        "fresh",
        "thread.deleted",
        json!({"id": "fresh", "deletedAt": iso(T0 + 20_000)}),
    );
    assert_eq!(raw_outbox(&path), before, "after the lifecycle");

    // Reopening runs schema initialization again; it keeps the table, index and rows.
    drop(store);
    let store = open(&path, &clock);
    assert_eq!(raw_outbox(&path), before, "after reopen");
    drop(store);

    // The retention sweep still protects a thread with a legacy row and leaves the rows alone.
    let now_ms = i64::try_from(T0 + 30 * DAY_MS).unwrap();
    let old_ms = i64::try_from(T0).unwrap();
    let sweep_dir = dir.0.join("sweep");
    std::fs::create_dir_all(&sweep_dir).unwrap();
    let turns = TurnStore::open(&sweep_dir.join("turns-v3.sqlite")).unwrap();
    settled_thread(&turns, "legacy", old_ms);
    settled_thread(&turns, "plain", old_ms);
    let report =
        crate::run_retention_sweep(&turns, Some(&path), now_ms, 14, u64::MAX).expect("sweep");
    let stubbed: Vec<&str> = report
        .stubbed_threads
        .iter()
        .map(|(id, _)| id.as_str())
        .collect();
    assert_eq!(
        stubbed,
        ["plain"],
        "the legacy row still protects its thread"
    );
    assert_ne!(
        turns.get_thread("legacy").unwrap().unwrap().status,
        "pruned_stub"
    );
    assert_eq!(turns.read_turns_after("legacy", None).unwrap().len(), 1);
    assert_eq!(raw_outbox(&path), before, "after the retention sweep");
    drop(turns);

    // Offline compaction copies the table, its index and its rows verbatim.
    crate::compact_v2_storage(&dir.0, 14, now_ms).expect("compact");
    assert_eq!(raw_outbox(&path), before, "after compaction");
    let store = open(&path, &clock);
    assert_eq!(
        raw_outbox(&path),
        before,
        "after reopening the compacted store"
    );
    drop(store);
}
