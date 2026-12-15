use super::*;
use crate::{HistoryAnchor, HistoryView, ThreadHistory, history::decode_cursor};

fn seed(conn: &Connection, count: usize, tool_size: usize) {
    conn.execute_batch(
        "INSERT INTO threads (id, project_id, activity_at, thread)
        VALUES ('t','p','now','{\"id\":\"t\"}')",
    )
    .unwrap();
    let tx = conn.unchecked_transaction().unwrap();
    let mut insert = tx
        .prepare("INSERT INTO entities VALUES ('t',?1,?2,?3,?3,?4,?5)")
        .unwrap();
    let output = "x".repeat(tool_size);
    // Match the reported thread at full scale. Smaller fixtures use regular
    // 33-item runs so tests can name exact prompts and fork points.
    let group = |n: i64| {
        if count == 5890 {
            n * 181 / 5890
        } else {
            n / 33
        }
    };
    for n in 0..i64::try_from(count).unwrap() {
        let number = group(n);
        let prompt = n == 0 || group(n - 1) != number;
        let run = format!("run-{number}");
        let id = format!("item-{n:05}");
        let mut item =
            json!({"id":id,"threadId":"t","ordinal":n/2,"runId":run,"status":"completed"});
        if prompt {
            let body = json!({"id":run,"ordinal":number,"status":"completed"});
            insert
                .execute(params!["runs", run, n, number, body.to_string()])
                .unwrap();
        }
        if prompt || group(n + 1) != number {
            item["type"] = json!(if prompt {
                "user_message"
            } else {
                "assistant_message"
            });
            item["inputIntent"] = json!("turn_start");
            item["createdBy"] = json!("user");
            item["messageId"] = json!(id);
            item["text"] = json!(format!("message {n}"));
            insert
                .execute(params!["messages", id, n, None::<i64>, item.to_string()])
                .unwrap();
        } else {
            item["type"] = json!("command_execution");
            item["output"] = json!(output);
        }
        insert
            .execute(params!["turnItems", id, n, n / 2, item.to_string()])
            .unwrap();
    }
    drop(insert);
    tx.commit().unwrap();
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "large SQLite fixture, run explicitly on Linux"]
fn large_history_reads() {
    fn bytes() -> u64 {
        std::fs::read_to_string("/proc/thread-self/io")
            .unwrap()
            .lines()
            .find_map(|s| s.strip_prefix("rchar: "))
            .unwrap()
            .parse()
            .unwrap()
    }
    for count in [589, 5890] {
        let path =
            std::env::temp_dir().join(format!("history-{count}-{}.sqlite", std::process::id()));
        let source = Connection::open(&path).unwrap();
        source.execute_batch(SCHEMA).unwrap();
        seed(&source, count, 76_500);
        drop(source);
        let start = std::time::Instant::now();
        let store = Store::open(&path).unwrap();
        eprintln!("{count} store open with migration {:?}", start.elapsed());
        store
            .conn
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA shrink_memory;")
            .unwrap();
        let db = store.reader();
        let start = std::time::Instant::now();
        let before = bytes();
        let window = db.bounded_thread("t").unwrap().unwrap();
        eprintln!(
            "{count} open {:?} {} bytes",
            start.elapsed(),
            bytes() - before
        );
        assert!(
            bytes() - before < 64 * 1024 * 1024,
            "open must not scan bodies"
        );
        let mut cursor = window.history_cursor.unwrap();
        for _ in 0..4 {
            let start = std::time::Instant::now();
            let before = bytes();
            let page = db
                .history_page(
                    "t",
                    1,
                    &decode_cursor(&cursor).unwrap(),
                    None,
                    HistoryView::Timeline,
                )
                .unwrap()
                .unwrap();
            eprintln!(
                "{count} older {:?} {} bytes",
                start.elapsed(),
                bytes() - before
            );
            assert!(
                bytes() - before < 64 * 1024 * 1024,
                "page must not scan bodies"
            );
            cursor = page["nextCursor"].as_str().unwrap().to_owned();
        }
        let start = std::time::Instant::now();
        let before = bytes();
        let outline = db.thread_outline("t").unwrap().unwrap();
        if count == 5890 {
            assert_eq!(outline.markers.len(), 181);
        }
        let mid = outline.markers[outline.markers.len() / 2].entry_id.clone();
        eprintln!(
            "{count} outline {:?} {} bytes",
            start.elapsed(),
            bytes() - before
        );
        assert!(bytes() - before < 12 * 1024 * 1024);
        for action in ["jump", "around", "after", "messages"] {
            let start = std::time::Instant::now();
            let before = bytes();
            let page = match action {
                "jump" => db.thread_window("t", &mid).unwrap().unwrap(),
                "after" => adjacent(
                    &db,
                    "t",
                    HistoryAnchor::After(mid.clone()),
                    HistoryView::Timeline,
                ),
                "messages" => adjacent(
                    &db,
                    "t",
                    HistoryAnchor::Around(mid.clone()),
                    HistoryView::Messages,
                ),
                _ => adjacent(
                    &db,
                    "t",
                    HistoryAnchor::Around(mid.clone()),
                    HistoryView::Timeline,
                ),
            };
            eprintln!(
                "{count} {action} {:?} {} bytes",
                start.elapsed(),
                bytes() - before
            );
            assert!(bytes() - before < 64 * 1024 * 1024);
            assert_eq!(ids(&page).contains(&mid), action != "after");
        }
        drop(store);
        std::fs::remove_file(path).unwrap();
    }
}

fn adjacent(db: &StoreRead<'_>, thread: &str, anchor: HistoryAnchor, view: HistoryView) -> Value {
    let ThreadHistory::Page(page) = db.history_window(thread, &anchor, view).unwrap() else {
        panic!("missing {anchor:?}")
    };
    page
}

fn ids(page: &Value) -> Vec<String> {
    page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["sourceItemId"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn midpoint_pages_keep_ties_and_concurrent_appends_in_both_views() {
    for view in [HistoryView::Timeline, HistoryView::Messages] {
        let store = Store::open(Path::new(":memory:")).unwrap();
        seed(&store.conn, 4620, 100);
        let db = store.reader();
        let middle = adjacent(&db, "t", HistoryAnchor::Around("item-02310".into()), view);
        let mut seen = ids(&middle);
        assert!(seen.contains(&"item-02310".to_owned()));
        assert!(middle["hasNewer"] == true && middle["hasMoreHistory"] == true);
        store
            .conn
            .execute_batch(
                r#"INSERT INTO entities VALUES ('t','turnItems','appended',4621,4621,2500,
        '{"id":"appended","threadId":"t","ordinal":2500,"type":"assistant_message"}')"#,
            )
            .unwrap();
        let mut older = middle.clone();
        let mut pages = 0;
        while let Some(cursor) = older["nextCursor"].as_str() {
            older = db
                .history_page("t", 2, &decode_cursor(cursor).unwrap(), None, view)
                .unwrap()
                .unwrap();
            let mut chunk = ids(&older);
            assert!(!chunk.is_empty());
            assert_eq!(older["hasNewer"], true);
            chunk.append(&mut seen);
            seen = chunk;
            pages += 1;
            assert!(pages < 100);
        }
        assert!(pages >= 2);
        let mut newer = middle;
        let mut pages = 0;
        while newer["hasNewer"] == true {
            newer = adjacent(
                &db,
                "t",
                HistoryAnchor::After(seen.last().unwrap().clone()),
                view,
            );
            assert!(!ids(&newer).is_empty());
            seen.extend(ids(&newer));
            pages += 1;
            assert!(pages < 100);
        }
        assert!(pages >= 2);
        let expected = (0..4620)
            .filter(|n| view == HistoryView::Timeline || matches!(n % 33, 0 | 32))
            .map(|n| format!("item-{n:05}"))
            .chain(["appended".to_owned()])
            .collect::<Vec<_>>();
        assert_eq!(seen, expected);
    }
}

#[test]
fn stale_anchors_and_fork_boundaries_follow_visibility() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    seed(&store.conn, 990, 256);
    let db = store.reader();
    let view = HistoryView::Timeline;
    let page = adjacent(&db, "t", HistoryAnchor::Around("item-00499".into()), view);
    let old = decode_cursor(page["nextCursor"].as_str().unwrap()).unwrap();
    let first = ids(&page)[0].clone();
    store
        .conn
        .execute(
            "DELETE FROM entities WHERE thread_id='t' AND kind='turnItems' AND id=?1",
            [&first],
        )
        .unwrap();
    let before = db.history_page("t", 2, &old, None, view).unwrap().unwrap();
    assert_eq!(ids(&before).last().unwrap(), "item-00448");
    for anchor in [
        HistoryAnchor::Around(first.clone()),
        HistoryAnchor::After(first),
    ] {
        assert_eq!(
            db.history_window("t", &anchor, view).unwrap(),
            ThreadHistory::InvalidCursor
        );
    }
    store.conn.execute_batch(r#"
        INSERT INTO threads (id,project_id,activity_at,thread) VALUES ('f','p','today',
        '{"id":"f","createdAt":"2026-03-01","forkedFrom":{"type":"run","threadId":"t","runId":"run-15"}}');
        UPDATE entities SET body=json_set(body,'$.status','rolled_back','$.completedAt','2026-04-01')
            WHERE kind='runs' AND id='run-15';
        UPDATE entities SET body=json_set(body,'$.status','rolled_back','$.completedAt','2026-02-01')
            WHERE kind='runs' AND id='run-14';
        INSERT INTO entities VALUES ('f','turnItems','child',991,991,1,
            '{"id":"child","threadId":"f","ordinal":1,"type":"user_message"}');
    "#).unwrap();
    let anchor = HistoryAnchor::Around("item-00495".into());
    assert_eq!(
        db.history_window("t", &anchor, view).unwrap(),
        ThreadHistory::InvalidCursor
    );
    let fork = adjacent(&db, "f", anchor, view);
    assert_eq!(ids(&fork).last().unwrap(), "child");
    assert_eq!(fork["hasNewer"], false);
    assert!(!ids(&fork).contains(&"item-00494".into()));
    assert_eq!(
        db.history_window("f", &HistoryAnchor::Around("item-00528".into()), view)
            .unwrap(),
        ThreadHistory::InvalidCursor
    );
    assert_eq!(
        ids(&adjacent(
            &db,
            "f",
            HistoryAnchor::After("item-00527".into()),
            view
        )),
        ["turn-item:fork:f", "child"]
    );
    store
        .conn
        .execute("UPDATE threads SET deleted=1 WHERE id='t'", [])
        .unwrap();
    assert_eq!(
        db.history_window("t", &HistoryAnchor::Around("item-00000".into()), view)
            .unwrap(),
        ThreadHistory::NotFound
    );
    assert_eq!(
        ids(&adjacent(
            &db,
            "f",
            HistoryAnchor::After("item-00527".into()),
            HistoryView::Messages
        )),
        ["child"]
    );
}

#[test]
fn migration_builds_existing_rows_and_rolls_back_descriptor_updates() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(SCHEMA).unwrap();
    seed(&conn, 99, 10);
    conn.execute_batch("CREATE INDEX thread_outline_rows ON entities(thread_id,ordinal,id)")
        .unwrap();
    schema::history_index(&conn).unwrap();
    schema::history_index(&conn).unwrap();
    let read = || {
        conn.query_row("SELECT descriptor ->> '$.text' FROM history_rows WHERE kind='turnItems' AND id='item-00000'",[],|row|row.get::<_,String>(0)).unwrap()
    };
    assert_eq!(read(), "message 0");
    conn.execute_batch("BEGIN; UPDATE entities SET body=json_set(body,'$.text','changed') WHERE kind='turnItems' AND id='item-00000';").unwrap();
    assert_eq!(read(), "changed");
    conn.execute_batch("ROLLBACK").unwrap();
    assert_eq!(read(), "message 0");
}

/// Fail at the SQLite boundary if selection touches even one unrelated tool or message
/// body, including a JSON predicate that would discard that row before returning it.
#[test]
fn body_reads_stay_inside_the_requested_neighborhood() {
    for count in [330, 3300] {
        let store = Store::open(Path::new(":memory:")).unwrap();
        seed(&store.conn, count, 32_768);
        let db = store.reader();
        store
            .conn
            .execute_batch(
                "CREATE TEMP TABLE allowed(id TEXT PRIMARY KEY);
          CREATE TEMP VIEW entities AS SELECT thread_id,kind,id,first_seq,seq,ordinal,
            CASE WHEN kind NOT IN ('turnItems','messages') OR id IN (SELECT id FROM allowed)
              THEN body ELSE json('unselected body') END AS body FROM main.entities;",
            )
            .unwrap();
        let outline = db.thread_outline("t").unwrap().unwrap();
        assert_eq!(outline.markers.len(), count / 33);
        let allow = |from: usize, to: usize| {
            store.conn.execute("DELETE FROM allowed", []).unwrap();
            for n in from..to {
                store
                    .conn
                    .execute("INSERT INTO allowed VALUES (?)", [format!("item-{n:05}")])
                    .unwrap();
            }
        };
        allow(count - 33, count);
        let window = db.bounded_thread("t").unwrap().unwrap();
        let cursor = decode_cursor(window.history_cursor.as_deref().unwrap()).unwrap();
        assert!(
            window.projection["visibleTurnItems"]
                .as_array()
                .unwrap()
                .len()
                < 33
        );
        allow(count - 66, count);
        let page = db
            .history_page("t", 1, &cursor, None, HistoryView::Timeline)
            .unwrap()
            .unwrap();
        assert!(page["items"].as_array().unwrap().len() < 34);
        let mid = count / 2;
        allow(mid - 40, mid + 40);
        let anchor = format!("item-{mid:05}");
        let jump = db.thread_window("t", &anchor).unwrap().unwrap();
        assert!(ids(&jump).contains(&anchor));
        for key in [
            HistoryAnchor::Around(anchor.clone()),
            HistoryAnchor::After(anchor),
        ] {
            let page = adjacent(&db, "t", key, HistoryView::Timeline);
            assert!(ids(&page).len() < 35);
            assert!(page.to_string().len() <= crate::history::PAGE_POLICY.max_encoded_bytes);
        }
    }
}

#[test]
fn oversized_anchor_and_work_only_pages_make_progress() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    seed(&store.conn, 132, 100);
    store.conn.execute("UPDATE entities SET body=json_set(body,'$.output',?1) WHERE kind='turnItems' AND id='item-00065'",["x".repeat(1_100_000)]).unwrap();
    let db = store.reader();
    let page = adjacent(
        &db,
        "t",
        HistoryAnchor::Around("item-00065".into()),
        HistoryView::Timeline,
    );
    assert_eq!(ids(&page), ["item-00065"]);
    assert_eq!(page["hasNewer"], true);
    let next = adjacent(
        &db,
        "t",
        HistoryAnchor::After("item-00065".into()),
        HistoryView::Timeline,
    );
    assert_eq!(ids(&next)[0], "item-00066");
    let older = db
        .history_page(
            "t",
            1,
            &decode_cursor(page["nextCursor"].as_str().unwrap()).unwrap(),
            None,
            HistoryView::Timeline,
        )
        .unwrap()
        .unwrap();
    assert_eq!(ids(&older).last().unwrap(), "item-00064");
}

#[test]
fn legacy_cursor_positions_and_inclusive_boundaries_still_work() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    seed(&store.conn, 330, 128);
    let db = store.reader();
    let before = |id: &str, position: u64, inclusive: bool| {
        let payload = json!({"v":1,"seq":1,"st":"t","si":id,"p":position,"inclusive":inclusive});
        let cursor = decode_cursor(&conn_support::base64::url_encode(
            payload.to_string().as_bytes(),
        ))
        .unwrap();
        let page = db
            .history_page("t", 2, &cursor, None, HistoryView::Timeline)
            .unwrap()
            .unwrap();
        ids(&page).pop().unwrap()
    };
    assert_eq!(before("item-00200", 200, false), "item-00199");
    assert_eq!(before("item-00200", 200, true), "item-00200");
    assert_eq!(before("missing", 200, false), "item-00199");
    assert_eq!(before("missing", 100, true), "item-00201");
}

#[test]
fn snapshot_keeps_pending_requests_and_scoped_messages() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    seed(&store.conn, 660, 200);
    store.conn.execute_batch(r#"
        INSERT INTO entities VALUES ('t','runtimeRequests','open',1,1,NULL,'{"id":"open","status":"pending"}');
        INSERT INTO entities VALUES ('t','turnItems','question',1,1,0,
            '{"id":"question","type":"user_input_request","threadId":"t","requestId":"open"}');
        INSERT INTO entities VALUES ('t','turnItems','closed',2,2,0,
            '{"id":"closed","type":"approval_request","threadId":"t","requestId":"closed"}');
        INSERT INTO entities VALUES ('t','messages','workflow',1,1,NULL,'{"id":"workflow","workflowScript":true}');
        INSERT INTO entities VALUES ('t','messages','delegated',1,1,NULL,'{"id":"delegated","delegatedCompletion":{}}');
    "#).unwrap();
    let page = store
        .reader()
        .bounded_thread("t")
        .unwrap()
        .unwrap()
        .projection;
    let has = |kind: &str, id: &str| {
        page[kind]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == id)
    };
    assert!(has("turnItems", "question"));
    assert!(!has("turnItems", "closed"));
    assert!(has("messages", "workflow") && has("messages", "delegated"));
    assert!(has("messages", "item-00659"));
    assert!(!has("messages", "item-00000"));
}
