use std::sync::Arc;
use std::time::Duration;

use conn_contract::attention::ConnAttentionKind as Kind;
use serde_json::{Value, json};

use super::*;
use crate::clock::{Clock, ManualClock};
use crate::store::{Draft, Store};

const T0: u64 = 1_795_000_000_000;

struct Fixture {
    store: Store,
    clock: Arc<ManualClock>,
    path: std::path::PathBuf,
    thread: Value,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_file(self.path.with_extension("sqlite-wal"));
        let _ = std::fs::remove_file(self.path.with_extension("sqlite-shm"));
    }
}

fn iso(ms: u64) -> String {
    conn_support::time::iso_from_ms(ms)
}

fn open(path: &std::path::Path, clock: &Arc<ManualClock>) -> Store {
    let mut store = Store::open(path).unwrap();
    store.set_clock(clock.clone());
    // Title refreshes stay on, as on a native host: they must not touch the attention tables.
    store.thread_push = Some(Arc::new(tokio::sync::Notify::new()));
    store
}

impl Fixture {
    fn new() -> Self {
        let path =
            std::env::temp_dir().join(format!("conn-attention-{}.sqlite", conn_support::uuid_v4()));
        let clock = Arc::new(ManualClock::at(T0));
        let store = open(&path, &clock);
        let thread = json!({
            "id": "t",
            "projectId": "p",
            "title": "Fix the build",
            "lineage": {"parentThreadId": null, "relationshipToParent": null, "rootThreadId": "t"},
            "createdAt": iso(T0),
            "archivedAt": null,
            "deletedAt": null,
            "lastVisitedAt": null,
        });
        let mut fixture = Self {
            store,
            clock,
            path,
            thread,
        };
        let thread = fixture.thread.clone();
        fixture.write(|tx| {
            tx.append(Draft::new("t", "thread.created", thread))
                .unwrap();
        });
        fixture
    }

    fn tick(&self, ms: u64) {
        self.clock.advance(Duration::from_millis(ms));
    }

    fn now(&self) -> u64 {
        self.clock.now_millis()
    }

    fn write(&mut self, f: impl FnOnce(&mut crate::store::Tx<'_>)) {
        let mut tx = self.store.tx().unwrap();
        f(&mut tx);
        tx.commit(None).unwrap();
    }

    fn run(&mut self, id: &str, ordinal: u64, status: &str) {
        self.tick(1_000);
        let at = iso(self.now());
        let done = matches!(status, "completed" | "failed" | "cancelled");
        let run = json!({
            "id": id, "ordinal": ordinal, "status": status,
            "requestedAt": at, "startedAt": at,
            "completedAt": if done { json!(at) } else { Value::Null },
        });
        self.write(|tx| {
            tx.append(Draft::new("t", "run.updated", run)).unwrap();
        });
    }

    fn request(&mut self, id: &str, kind: &str, status: &str) {
        self.tick(1_000);
        let request =
            json!({"id": id, "kind": kind, "status": status, "createdAt": iso(self.now())});
        self.write(|tx| {
            tx.append(Draft::new("t", "runtime-request.updated", request))
                .unwrap();
        });
    }

    fn update_thread(&mut self, change: Value) {
        self.tick(1_000);
        for (key, value) in change.as_object().unwrap() {
            self.thread[key] = value.clone();
        }
        let thread = self.thread.clone();
        self.write(|tx| {
            tx.append(Draft::new("t", "thread.updated", thread))
                .unwrap();
        });
    }

    fn shell(&self) -> Value {
        self.store.stored_shell("t").unwrap().unwrap()
    }

    /// Every shell change recorded so far, oldest first.
    fn changes(&self) -> Vec<Value> {
        self.store
            .shell_changes_since(0)
            .unwrap()
            .unwrap_or_default()
    }

    fn count(&self, table: &str) -> i64 {
        self.store
            .raw()
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap()
    }
}

/// Every row of `table` with every column as SQL text (`quote`), in rowid order: equal dumps
/// mean byte-for-byte equal rows.
fn dump(conn: &rusqlite::Connection, table: &str) -> Vec<String> {
    let columns: Vec<String> = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .unwrap()
        .query_map([], |row| row.get::<_, String>(1))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let select = columns
        .iter()
        .map(|c| format!("quote(\"{c}\")"))
        .collect::<Vec<_>>()
        .join(" || '|' || ");
    conn.prepare(&format!(
        "SELECT {select} FROM {table} ORDER BY {}",
        columns.join(", ")
    ))
    .unwrap()
    .query_map([], |row| row.get::<_, String>(0))
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

/// The schema text SQLite stores for the attention tables and indexes.
fn schema_of(conn: &rusqlite::Connection) -> Vec<String> {
    conn.prepare(
        "SELECT type || ' ' || name || ' ' || COALESCE(sql, '') FROM sqlite_master
         WHERE name LIKE 'attention_%' ORDER BY name",
    )
    .unwrap()
    .query_map([], |row| row.get::<_, String>(0))
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

fn shell_with(extra: Value) -> Value {
    let mut row = json!({
        "id": "t", "title": "T", "lineage": {}, "archivedAt": null, "deletedAt": null,
        "status": "running", "latestRunId": "r1", "pendingRuntimeRequest": null,
    });
    for (key, value) in extra.as_object().unwrap() {
        row[key] = value.clone();
    }
    row
}

#[test]
fn shell_need_names_each_kind() {
    let request =
        |kind: &str| shell_with(json!({"pendingRuntimeRequest": {"id": "q1", "kind": kind}}));
    assert_eq!(
        shell_need(&request("command")),
        Some((Kind::Approval, Some("q1".into()), "q1".into()))
    );
    assert_eq!(
        shell_need(&request("user_input")),
        Some((Kind::Input, Some("q1".into()), "q1".into()))
    );
    assert_eq!(
        shell_need(&request("auth_refresh")),
        None,
        "not an approval"
    );
    assert_eq!(
        shell_need(&shell_with(json!({"pendingRuntimeRequest": {"id": "q1"}}))),
        None,
        "a request without a kind"
    );
    assert_eq!(
        shell_need(&shell_with(json!({"status": "failed"}))),
        Some((Kind::TurnFailed, None, "r1".into()))
    );
    assert_eq!(
        shell_need(&shell_with(json!({"status": "completed"}))),
        Some((Kind::TurnFinished, None, "r1".into()))
    );
    assert_eq!(shell_need(&shell_with(json!({}))), None, "a running turn");
    assert_eq!(
        shell_need(&shell_with(
            json!({"status": "completed", "latestRunId": null})
        )),
        None,
        "no run"
    );
}

#[test]
fn a_monitor_holds_a_wake_completion_but_a_pull_request_watch_does_not() {
    let wake = |task: &str| {
        shell_with(json!({
            "status": "completed",
            "latestRunBackgroundWake": true,
            "pendingBackgroundTasks": [{"taskId": task, "kind": "monitor"}],
        }))
    };
    assert_eq!(shell_need(&wake("m1")), None);
    assert_eq!(
        shell_need(&wake("pull-request-watch:github.com/a/b#1")),
        Some((Kind::TurnFinished, None, "r1".into()))
    );
}

#[test]
fn only_listed_top_level_threads_are_eligible() {
    assert!(eligible(&shell_with(json!({}))));
    let fork = json!({"lineage": {"parentThreadId": "p", "relationshipToParent": "fork", "rootThreadId": "p"}});
    assert!(eligible(&shell_with(fork)), "a fork is top level");
    let subagent = json!({"lineage": {"parentThreadId": "p", "relationshipToParent": "subagent", "rootThreadId": "p"}});
    let delegated = json!({"delegatedFrom": {"environmentId": "e", "threadId": "x"}});
    let side_chat = json!({"lineage": {"parentThreadId": "p", "relationshipToParent": "fork", "rootThreadId": "p", "sideChat": true}});
    let archived = json!({"archivedAt": iso(T0)});
    let deleted = json!({"deletedAt": iso(T0)});
    for extra in [subagent, delegated, side_chat, archived, deleted] {
        assert!(!eligible(&shell_with(extra.clone())), "{extra}");
    }
}

/// A pending secret reaches the stored shell as a blocking `user_input` request.
#[test]
fn a_pending_secret_is_input() {
    let mut f = Fixture::new();
    f.run("r1", 1, "running");
    f.tick(1_000);
    let item = json!({
        "id": "secret-1", "type": "secret_request", "status": "waiting", "runId": "r1",
        "nodeId": "n1", "startedAt": iso(f.now()), "updatedAt": iso(f.now()),
    });
    f.write(|tx| {
        tx.append(Draft::new("t", "turn-item.updated", item))
            .unwrap();
    });
    assert_eq!(
        shell_need(&f.shell()),
        Some((Kind::Input, Some("secret-1".into()), "secret-1".into()))
    );
}

/// A request answered behind the shown one changes only `openRequests`: the shell row moves
/// (a shell change the event stream reads), and no attention or thread-push row is written.
#[test]
fn a_hidden_answer_changes_open_requests_and_nothing_else() {
    let mut f = Fixture::new();
    f.run("r1", 1, "running");
    f.request("q1", "user_input", "pending");
    f.request("p1", "command", "pending");
    let shell = f.shell();
    assert_eq!(shell["pendingRuntimeRequest"]["id"], "p1");
    let open: Vec<&str> = shell["openRequests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert_eq!(open, ["q1", "p1"]);
    assert_eq!(shell["openRequests"][0]["kind"], "user_input");
    let (pushes_before, changes_before) = (f.count("thread_push_outbox"), f.changes());

    f.request("q1", "user_input", "resolved");
    let shell = f.shell();
    assert_eq!(shell["pendingRuntimeRequest"]["id"], "p1");
    assert_eq!(
        shell["openRequests"],
        json!([shell["pendingRuntimeRequest"]])
    );
    let changes = f.changes();
    assert_eq!(changes.len(), changes_before.len() + 1, "one shell change");
    assert_eq!(
        changes.last().unwrap()["thread"]["openRequests"][0]["id"],
        "p1"
    );
    assert_eq!(f.count("attention_outbox"), 0, "no attention row");
    assert_eq!(
        f.count("thread_push_outbox"),
        pushes_before,
        "no thread-push row"
    );

    f.request("p1", "command", "resolved");
    assert!(f.shell().get("openRequests").is_none());
}

/// Regression for plan 227, 2D-3: a store an older release left with unsent attention rows
/// keeps its tables, indexes and rows byte for byte through approvals, answers, turn ends,
/// renames, visits and two restarts. Nothing reads, sends, retries or deletes them.
#[test]
fn historical_attention_rows_survive_restarts_unchanged() {
    let mut f = Fixture::new();
    // What the removed writer left: one row due long ago, one mid-retry, one in its grace,
    // a clear, and the sent keys.
    f.store
        .raw()
        .execute_batch(
            "INSERT INTO attention_outbox (event_id, type, kind, thread_id, request_id,
               occurred_at, thread_title, created_ms, next_attempt_ms, attempts) VALUES
             ('01JOLD00000000000000000001', 'attention', 'approval', 't', 'q0',
              '2026-11-01T00:00:00.000Z', 'Old title', 1, 0, 0),
             ('01JOLD00000000000000000002', 'attention', 'turn_finished', 't', NULL,
              '2026-11-01T00:00:01.000Z', 'Old title', 2, 1795000000500, 3),
             ('01JOLD00000000000000000003', 'attention_cleared', NULL, 't', 'q0',
              '2026-11-01T00:00:02.000Z', NULL, 3, 9223372036854775807, 0),
             ('01JOLD00000000000000000004', 'attention', 'turn_finished', 't', NULL,
              '2026-11-01T00:00:03.000Z', 'Old title', 1795000000000, 1795000004000, 0);
             INSERT INTO attention_sent (thread_id, key, request_id, sent_ms, cleared) VALUES
             ('t', 'approval:q0', 'q0', 1, 1),
             ('t', 'turn_finished:r0', NULL, 2, 0);",
        )
        .unwrap();
    let before = (
        dump(f.store.raw(), "attention_outbox"),
        dump(f.store.raw(), "attention_sent"),
        schema_of(f.store.raw()),
    );
    assert_eq!(before.0.len(), 4);
    assert_eq!(before.1.len(), 2);
    assert_eq!(before.2.len(), 4, "two tables, two indexes: {:?}", before.2);

    for restart in 0..2 {
        // The shell changes the removed writer acted on, including the ones that cleared,
        // cancelled or aged out its rows.
        let run = format!("r{}", restart + 1);
        f.run(&run, restart + 1, "running");
        f.request(&format!("q{restart}"), "command", "pending");
        f.request(&format!("q{restart}"), "command", "resolved");
        f.run(&run, restart + 1, "completed");
        f.update_thread(json!({"title": format!("Renamed {restart}")}));
        f.update_thread(json!({"lastVisitedAt": iso(f.now())}));
        f.tick(2 * 60 * 60 * 1000);
        let reopened = open(&f.path, &f.clock);
        f.store = reopened;
        let after = (
            dump(f.store.raw(), "attention_outbox"),
            dump(f.store.raw(), "attention_sent"),
            schema_of(f.store.raw()),
        );
        assert_eq!(after, before, "after restart {restart}");
    }
    assert_eq!(
        shell_need(&f.shell()),
        Some((Kind::TurnFinished, None, "r2".into())),
        "the event stream still classifies the thread"
    );
}

#[test]
fn ulids_encode_time_then_randomness() {
    // The time of the ULID spec's example id, 01ARYZ6S41…
    assert_eq!(
        ulid_from(1_469_918_176_385, [0; 10]),
        "01ARYZ6S410000000000000000",
        "ULID spec timestamp encoding"
    );
    assert_eq!(
        ulid_from(0, [0xFF; 10]),
        "0000000000ZZZZZZZZZZZZZZZZ",
        "max random bits"
    );
    let (a, b) = (ulid(1_000), ulid(2_000));
    assert_eq!(a.len(), 26, "canonical ULID length");
    assert!(a < b, "{a} {b}");
}
