use std::sync::Arc;
use std::time::Duration;

use rusqlite::params;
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

fn open(path: &std::path::Path, clock: &Arc<ManualClock>, on: bool) -> Store {
    let mut store = Store::open(path).unwrap();
    store.set_clock(clock.clone());
    if on {
        store.thread_push = Some(Arc::new(tokio::sync::Notify::new()));
    }
    store
}

impl Fixture {
    fn new(on: bool) -> Self {
        Self::with_thread(on, json!({}))
    }

    /// A thread with `extra` laid over a plain top-level thread, created idle.
    fn with_thread(on: bool, extra: Value) -> Self {
        let path = std::env::temp_dir().join(format!(
            "conn-thread-push-{}.sqlite",
            conn_support::uuid_v4()
        ));
        let clock = Arc::new(ManualClock::at(T0));
        let store = open(&path, &clock, on);
        let mut thread = Self::thread_json("t", "New thread", extra);
        let mut fixture = Self {
            store,
            clock,
            path,
            thread: Value::Null,
        };
        fixture.write(|tx| {
            tx.append(Draft::new("t", "thread.created", thread.clone()))
                .unwrap();
        });
        fixture.thread = std::mem::take(&mut thread);
        fixture
    }

    fn thread_json(id: &str, title: &str, extra: Value) -> Value {
        let mut thread = json!({
            "id": id,
            "projectId": "p",
            "title": title,
            "lineage": {"parentThreadId": null, "relationshipToParent": null, "rootThreadId": id},
            "createdAt": iso(T0),
            "archivedAt": null,
            "deletedAt": null,
            "lastVisitedAt": null,
        });
        for (key, value) in extra.as_object().unwrap() {
            thread[key] = value.clone();
        }
        thread
    }

    fn create_extra_thread(&mut self, id: &str, title: &str, extra: Value) -> Value {
        let thread = Self::thread_json(id, title, extra);
        self.write(|tx| {
            tx.append(Draft::new(id, "thread.created", thread.clone()))
                .unwrap();
        });
        thread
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
        self.run_on("t", id, ordinal, status);
    }

    fn run_on(&mut self, thread_id: &str, id: &str, ordinal: u64, status: &str) {
        self.tick(1_000);
        let at = iso(self.now());
        let done = matches!(status, "completed" | "failed" | "cancelled");
        let run = json!({
            "id": id, "ordinal": ordinal, "status": status,
            "requestedAt": at, "startedAt": at,
            "completedAt": if done { json!(at) } else { Value::Null },
        });
        self.write(|tx| {
            tx.append(Draft::new(thread_id, "run.updated", run))
                .unwrap();
        });
    }

    fn update_thread(&mut self, change: Value) {
        let mut thread = self.thread.clone();
        self.update_thread_value("t", &mut thread, change);
        self.thread = thread;
    }

    fn update_thread_value(&mut self, thread_id: &str, thread: &mut Value, change: Value) {
        self.tick(1_000);
        for (key, value) in change.as_object().unwrap() {
            thread[key] = value.clone();
        }
        let next = thread.clone();
        self.write(|tx| {
            tx.append(Draft::new(thread_id, "thread.updated", next))
                .unwrap();
        });
    }

    fn delete_thread(&mut self, thread_id: &str) {
        self.tick(1_000);
        let at = iso(self.now());
        self.write(|tx| {
            tx.append(Draft::new(
                thread_id,
                "thread.deleted",
                json!({"id": thread_id, "deletedAt": at}),
            ))
            .unwrap();
        });
    }

    /// Seeds a genuinely preexisting pending row, as left by an older server version.
    fn seed_preexisting(&self, thread_id: &str, title: &str, next_attempt_ms: u64, attempts: u32) {
        self.store
            .raw()
            .execute(
                "INSERT INTO thread_push_outbox (thread_id, title, next_attempt_ms, attempts)
                 VALUES (?1, ?2, ?3, ?4)",
                params![
                    thread_id,
                    title,
                    next_attempt_ms as i64,
                    i64::from(attempts)
                ],
            )
            .unwrap();
    }

    fn raw_outbox(&self) -> Vec<(String, String, u64, u32)> {
        let mut stmt = self
            .store
            .raw()
            .prepare(
                "SELECT thread_id, title, next_attempt_ms, attempts
                 FROM thread_push_outbox ORDER BY thread_id",
            )
            .unwrap();
        stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                u64::try_from(row.get::<_, i64>(2)?).unwrap(),
                u32::try_from(row.get::<_, i64>(3)?).unwrap(),
            ))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
    }

    fn shell_title_stored(&self, thread_id: &str) -> Option<String> {
        let raw: Option<String> = self
            .store
            .raw()
            .query_row(
                "SELECT shell FROM threads WHERE id = ?1",
                [thread_id],
                |row| row.get(0),
            )
            .optional()
            .unwrap()
            .flatten();
        raw.and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| v["title"].as_str().map(str::to_owned))
    }
}

#[test]
fn new_thread_lifecycle_never_inserts_outbox_rows() {
    let mut f = Fixture::new(true);
    assert!(f.raw_outbox().is_empty());

    f.run("r1", 1, "running");
    assert!(
        f.raw_outbox().is_empty(),
        "first run must not insert a retired outbox row"
    );

    f.update_thread(json!({"title": "Renamed after first run"}));
    assert_eq!(
        f.shell_title_stored("t").as_deref(),
        Some("Renamed after first run")
    );
    assert!(
        f.raw_outbox().is_empty(),
        "rename must not insert a retired outbox row"
    );

    f.run("r1", 1, "completed");
    f.run("r2", 2, "running");
    assert!(f.raw_outbox().is_empty());

    f.update_thread(json!({"archivedAt": iso(f.now())}));
    f.update_thread(json!({"title": "Archived title"}));
    f.update_thread(json!({"archivedAt": Value::Null}));
    assert_eq!(f.shell_title_stored("t").as_deref(), Some("Archived title"));
    assert!(f.raw_outbox().is_empty());

    f.delete_thread("t");
    assert!(f.raw_outbox().is_empty());
}

#[test]
fn rename_updates_only_title_of_preexisting_pending_row_without_resetting_schedule() {
    let mut f = Fixture::new(true);
    f.update_thread(json!({"title": "Before the run"}));
    f.run("r1", 1, "running");
    assert!(f.raw_outbox().is_empty());

    // Simulate a genuinely preexisting pending row from an older server release.
    let scheduled_at = T0 + 999_999;
    f.seed_preexisting("t", "Before the run", scheduled_at, 3);

    f.update_thread(json!({"title": "  Fix the build  "}));
    assert_eq!(
        f.raw_outbox(),
        vec![("t".into(), "Fix the build".into(), scheduled_at, 3)],
        "rename must update only title, preserving identity, attempts and next_attempt_ms"
    );

    f.update_thread(json!({"title": "Fix the build"}));
    f.update_thread(json!({"title": "   "}));
    assert_eq!(
        f.raw_outbox(),
        vec![("t".into(), "Fix the build".into(), scheduled_at, 3)],
        "same or blank title must leave preexisting row unchanged"
    );

    // Archiving must not delete or rewrite the pending row; unarchiving refreshes eligible title.
    f.update_thread(json!({"archivedAt": iso(f.now())}));
    f.update_thread(json!({"title": "Updated while archived"}));
    assert_eq!(
        f.raw_outbox(),
        vec![("t".into(), "Fix the build".into(), scheduled_at, 3)],
        "renaming while archived must not touch preexisting row"
    );

    f.update_thread(json!({"archivedAt": Value::Null}));
    assert_eq!(
        f.raw_outbox(),
        vec![("t".into(), "Updated while archived".into(), scheduled_at, 3)],
        "unarchiving must refresh latest eligible title while preserving schedule and attempts"
    );

    // Deleting the thread must not purge or add rows.
    f.delete_thread("t");
    assert_eq!(
        f.raw_outbox(),
        vec![("t".into(), "Updated while archived".into(), scheduled_at, 3)]
    );
}

#[test]
fn multiple_preexisting_rows_keep_schedules_while_new_threads_create_no_jobs() {
    let mut f = Fixture::new(true);
    f.run("r1", 1, "running");
    let mut old2 = f.create_extra_thread("old-2", "Old Two", json!({}));
    f.run_on("old-2", "r2", 1, "running");

    let due1 = T0 + 5_000;
    let due2 = T0 + 300_000;
    f.seed_preexisting("t", "New thread", due1, 1);
    f.seed_preexisting("old-2", "Old Two", due2, 4);

    // Rename first preexisting thread; keep second preexisting thread unchanged across a new run.
    f.update_thread(json!({"title": "Old One Revised"}));
    f.run_on("old-2", "r2", 1, "completed");
    f.run_on("old-2", "r3", 2, "running");

    // Create, run, rename, archive, and delete a brand-new thread.
    let mut fresh = f.create_extra_thread("new-1", "Fresh Thread", json!({}));
    f.run_on("new-1", "rn1", 1, "running");
    f.update_thread_value("new-1", &mut fresh, json!({"title": "Fresh Renamed"}));
    assert_eq!(
        f.shell_title_stored("new-1").as_deref(),
        Some("Fresh Renamed")
    );
    f.update_thread_value("new-1", &mut fresh, json!({"archivedAt": iso(f.now())}));
    f.delete_thread("new-1");

    // Rename old-2 as well to confirm both rows track their own latest eligible titles.
    f.update_thread_value("old-2", &mut old2, json!({"title": "Old Two Revised"}));

    assert_eq!(
        f.raw_outbox(),
        vec![
            ("old-2".into(), "Old Two Revised".into(), due2, 4),
            ("t".into(), "Old One Revised".into(), due1, 1),
        ]
    );
}

#[test]
fn nothing_is_written_when_thread_push_is_off() {
    let mut f = Fixture::new(false);
    f.run("r1", 1, "running");
    f.update_thread(json!({"title": "Fix the build"}));
    assert!(f.raw_outbox().is_empty());

    let scheduled_at = T0 + 10_000;
    f.seed_preexisting("t", "Original", scheduled_at, 2);
    f.update_thread(json!({"title": "Renamed with push off"}));
    assert_eq!(
        f.raw_outbox(),
        vec![("t".into(), "Original".into(), scheduled_at, 2)]
    );
}

#[test]
fn delegated_children_side_chats_and_archived_threads_are_skipped() {
    let subagent = json!({"lineage": {"parentThreadId": "p", "relationshipToParent": "subagent", "rootThreadId": "p"}});
    let delegated = json!({"delegatedFrom": {"environmentId": "e", "threadId": "x"}});
    let side_chat = json!({"lineage": {"parentThreadId": "p", "relationshipToParent": "fork", "rootThreadId": "p", "sideChat": true}});
    let archived = json!({"archivedAt": iso(T0)});
    let untitled = json!({"title": ""});
    for extra in [subagent, delegated, side_chat, archived, untitled] {
        let mut f = Fixture::with_thread(true, extra.clone());
        f.run("r1", 1, "running");
        assert!(f.raw_outbox().is_empty(), "{extra}");

        let scheduled_at = T0 + 7_000;
        f.seed_preexisting("t", "Preexisting", scheduled_at, 2);
        f.update_thread(json!({"title": "Changed"}));
        if extra.get("title").is_some() {
            // Once an untitled top-level thread gets a real title, it becomes eligible.
            assert_eq!(
                f.raw_outbox(),
                vec![("t".into(), "Changed".into(), scheduled_at, 2)],
                "{extra}"
            );
        } else {
            assert_eq!(
                f.raw_outbox(),
                vec![("t".into(), "Preexisting".into(), scheduled_at, 2)],
                "{extra}"
            );
        }
    }
}

#[test]
fn the_outbox_survives_a_restart() {
    let mut f = Fixture::new(true);
    f.run("r1", 1, "running");
    f.seed_preexisting("t", "New thread", T0 + 5_000, 2);
    f.seed_preexisting("t2", "Second row", T0 + 30_000, 5);
    let reopened = open(&f.path, &f.clock, true);
    f.store = reopened;
    assert_eq!(next_due(f.store.raw()).unwrap(), Some(T0 + 5_000));
    assert!(due(f.store.raw(), T0 + 4_999, 10).unwrap().is_empty());
    let rows = due(f.store.raw(), T0 + 5_000, 10).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].thread_id, "t");
    assert_eq!(rows[0].attempts, 2);
    assert_eq!(
        f.raw_outbox(),
        vec![
            ("t".into(), "New thread".into(), T0 + 5_000, 2),
            ("t2".into(), "Second row".into(), T0 + 30_000, 5),
        ]
    );
}

#[test]
fn delivery_and_retry_leave_a_newer_title_alone() {
    let mut f = Fixture::new(true);
    f.run("r1", 1, "running");
    let scheduled_at = T0 + 1_000;
    f.seed_preexisting("t", "New thread", scheduled_at, 2);
    f.update_thread(json!({"title": "Fix the build"}));
    let conn = f.store.raw();
    delivered(conn, "t", "New thread").unwrap();
    retry(conn, "t", "New thread", 4, T0 + 999_999).unwrap();
    assert_eq!(
        f.raw_outbox(),
        vec![("t".into(), "Fix the build".into(), scheduled_at, 2)]
    );
    delivered(conn, "t", "Fix the build").unwrap();
    assert_eq!(next_due(conn).unwrap(), None);

    // Renaming after delivery must never re-insert a row.
    f.update_thread(json!({"title": "After delivery"}));
    assert!(f.raw_outbox().is_empty());
}
