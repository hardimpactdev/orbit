//! Oversized tool output: the newest value stays readable whether or not its cold copy is
//! written.
use super::*;
use conn_provider::ProviderEvent;
use std::os::unix::fs::PermissionsExt as _;

const ITEM: &str = "cmd-big";

fn command(provider_thread: &str, status: &str, output: &str) -> ProviderEvent {
    let mut item = json!({"id": ITEM, "threadId": "t1", "runId": "run:t1:1", "nodeId": null,
        "providerThreadId": provider_thread, "providerTurnId": "turn:run:t1:1",
        "nativeItemRef": {"driver": "claudeAgent", "nativeId": "call-big", "strength": "strong"},
        "parentItemId": null, "ordinal": 8, "type": "command_execution", "input": "cat big.log",
        "status": status, "title": null, "startedAt": "2026-01-01T00:00:00Z",
        "completedAt": null, "updatedAt": "2026-01-01T00:00:01Z", "output": output});
    if status != "running" {
        item["completedAt"] = item["updatedAt"].clone();
    }
    ProviderEvent::TurnItemUpdated {
        turn_item: from_json(item).unwrap(),
    }
}

/// The stored event that carries `output`'s first byte, as the thread stream delivers it.
async fn stored<E: serde::Serialize>(
    stream: &mut Subscription<conn_contract::ThreadStreamItem, E>,
    first: char,
) -> Value {
    loop {
        let update = next(stream).await;
        let payload = &update["event"]["payload"];
        if update["event"]["type"] == "turn-item.updated"
            && payload["id"] == ITEM
            && payload["output"]
                .as_str()
                .is_some_and(|o| o.starts_with(first))
        {
            return payload.clone();
        }
    }
}

async fn read_item(engine: &SqliteEngine) -> Value {
    call(
        engine,
        "orchestration.getTurnItem",
        json!({"threadId": "t1", "itemId": ITEM}),
    )
    .await
    .unwrap()["item"]
        .clone()
}

async fn session(
    db: &TempDb,
    store: Option<crate::TurnStore>,
) -> (
    SqliteEngine,
    Subscription<conn_contract::ThreadStreamItem, conn_contract::GetThreadProjectionError>,
    tokio::sync::mpsc::Sender<ProviderEvent>,
    String,
) {
    let fake = FakeProvider::new("fake");
    let handle = fake.last_events.clone();
    let (engine, stream) = hanging_turn(db, vec![fake], "fake").await;
    if let Some(store) = store {
        engine.attach_turn_hub(Arc::new(crate::ThreadActorHub::new(Arc::new(store))));
    }
    let tx = crate::lock(&handle).as_ref().unwrap().upgrade().unwrap();
    let provider_thread = provider_thread_of_t1(&engine).await;
    (engine, stream, tx, provider_thread)
}

/// Asserts the prior inline limit: head and tail of the newest output, at most 128 KiB, and
/// not marked as moved to cold storage.
fn assert_inline_fallback(item: &Value, byte: char, total: usize) {
    let output = item["output"].as_str().unwrap();
    assert!(output.len() > 100 * 1024, "kept {} bytes", output.len());
    assert!(output.len() <= 128 * 1024, "kept {} bytes", output.len());
    assert!(output.starts_with(byte) && output.ends_with(byte));
    assert!(output.contains(&format!("[truncated {} bytes]", total - 128 * 1024)));
    assert_ne!(item["outputOmitted"], true);
}

#[tokio::test]
async fn without_a_turn_store_oversized_output_keeps_the_128_kib_inline_limit() {
    let db = TempDb::new("cold-output-no-hub");
    let (engine, mut stream, tx, pt) = session(&db, None).await;
    let big = "a".repeat(200 * 1024);
    tx.send(command(&pt, "completed", &big)).await.unwrap();
    assert_inline_fallback(&stored(&mut stream, 'a').await, 'a', big.len());
    assert_inline_fallback(&read_item(&engine).await, 'a', big.len());
}

#[tokio::test]
async fn an_unavailable_cold_store_keeps_the_128_kib_inline_limit() {
    let db = TempDb::new("cold-output-no-cold");
    let store = crate::TurnStore::open_in_memory().unwrap();
    let (engine, mut stream, tx, pt) = session(&db, Some(store)).await;
    let big = "a".repeat(200 * 1024);
    tx.send(command(&pt, "completed", &big)).await.unwrap();
    assert_inline_fallback(&stored(&mut stream, 'a').await, 'a', big.len());
    assert_inline_fallback(&read_item(&engine).await, 'a', big.len());
}

#[tokio::test]
async fn a_written_cold_copy_is_tiered_and_follows_event_order() {
    let db = TempDb::new("cold-output-order");
    let store = crate::TurnStore::open(&db.0.join("turns-v3.sqlite")).unwrap();
    let (engine, mut stream, tx, pt) = session(&db, Some(store)).await;
    let older = "a".repeat(20 * 1024);
    let newer = "b".repeat(20 * 1024);
    tx.send(command(&pt, "running", &older)).await.unwrap();
    tx.send(command(&pt, "completed", &newer)).await.unwrap();
    let event = stored(&mut stream, 'b').await;
    assert_eq!(event["outputOmitted"], true, "tiered to a preview");
    assert!(event["output"].as_str().unwrap().len() <= 2 * 1024);
    // The newer event's cold copy was written before the event was stored, after the older one.
    assert_eq!(read_item(&engine).await["output"], json!(newer));
}

/// Stores a 20 KiB output of `a`s and waits, by condition, until its cold copy is readable.
async fn seed_older_cold_copy<E: serde::Serialize>(
    engine: &SqliteEngine,
    stream: &mut Subscription<conn_contract::ThreadStreamItem, E>,
    tx: &tokio::sync::mpsc::Sender<ProviderEvent>,
    provider_thread: &str,
) {
    let older = "a".repeat(20 * 1024);
    tx.send(command(provider_thread, "running", &older))
        .await
        .unwrap();
    stored(stream, 'a').await;
    for _ in 0..500 {
        if read_item(engine).await["output"] == json!(older) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the older cold copy was never written");
}

#[tokio::test]
async fn an_older_cold_copy_never_replaces_the_fallback_of_a_failed_write() {
    let db = TempDb::new("cold-output-stale-failed");
    let store = crate::TurnStore::open(&db.0.join("turns-v3.sqlite")).unwrap();
    let (engine, mut stream, tx, pt) = session(&db, Some(store)).await;
    seed_older_cold_copy(&engine, &mut stream, &tx, &pt).await;
    // The next cold write fails; the older copy stays readable.
    let cold = db.0.join("cold");
    for entry in std::fs::read_dir(&cold).unwrap() {
        let path = entry.unwrap().path();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
    }
    std::fs::set_permissions(&cold, std::fs::Permissions::from_mode(0o555)).unwrap();
    let newer = "b".repeat(200 * 1024);
    tx.send(command(&pt, "completed", &newer)).await.unwrap();
    let event = stored(&mut stream, 'b').await;
    let read = read_item(&engine).await;
    std::fs::set_permissions(&cold, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_inline_fallback(&read, 'b', newer.len());
    assert_inline_fallback(&event, 'b', newer.len());
}

#[tokio::test]
async fn an_older_cold_copy_never_replaces_a_newer_small_output() {
    let db = TempDb::new("cold-output-stale-small");
    let store = crate::TurnStore::open(&db.0.join("turns-v3.sqlite")).unwrap();
    let (engine, mut stream, tx, pt) = session(&db, Some(store)).await;
    seed_older_cold_copy(&engine, &mut stream, &tx, &pt).await;
    tx.send(command(&pt, "completed", "c-small")).await.unwrap();
    stored(&mut stream, 'c').await;
    assert_eq!(read_item(&engine).await["output"], "c-small");
}

#[tokio::test]
async fn a_file_change_with_two_cold_fields_reads_back_both() {
    let db = TempDb::new("cold-output-file-change");
    let store = crate::TurnStore::open(&db.0.join("turns-v3.sqlite")).unwrap();
    let (engine, mut stream, tx, pt) = session(&db, Some(store)).await;
    // Codex's shape for a patch over many paths (`mapper.rs`): one combined `diffStr` and one
    // `changes` entry per path, each over 8 KiB.
    let changes: Vec<Value> = (0..400)
        .map(|n| json!({"operation": "update", "path": format!("src/module_{n}/file.rs")}))
        .collect();
    let diff: String = (0..400)
        .map(|n| format!("--- a/src/module_{n}/file.rs\n+++ b/src/module_{n}/file.rs\n+line\n"))
        .collect();
    let item = json!({"id": "patch-big", "threadId": "t1", "runId": "run:t1:1", "nodeId": null,
        "providerThreadId": pt, "providerTurnId": "turn:run:t1:1",
        "nativeItemRef": {"driver": "claudeAgent", "nativeId": "call-patch", "strength": "strong"},
        "parentItemId": null, "ordinal": 9, "type": "file_change", "status": "completed",
        "title": null, "startedAt": "2026-01-01T00:00:00Z",
        "completedAt": "2026-01-01T00:00:01Z", "updatedAt": "2026-01-01T00:00:01Z",
        "fileName": "src/module_0/file.rs", "diffStr": diff, "changes": changes});
    tx.send(ProviderEvent::TurnItemUpdated {
        turn_item: from_json(item).unwrap(),
    })
    .await
    .unwrap();
    let event = loop {
        let update = next(&mut stream).await;
        if update["event"]["type"] == "turn-item.updated"
            && update["event"]["payload"]["id"] == "patch-big"
        {
            break update["event"]["payload"].clone();
        }
    };
    assert_eq!(event["outputOmitted"], true, "both fields tiered");
    assert_ne!(event["diffStr"], json!(diff));
    assert_ne!(event["changes"], json!(changes));
    let read = call(
        &engine,
        "orchestration.getTurnItem",
        json!({"threadId": "t1", "itemId": "patch-big"}),
    )
    .await
    .unwrap()["item"]
        .clone();
    assert_eq!(read["diffStr"], json!(diff), "diffStr read back in full");
    assert_eq!(read["changes"], json!(changes), "changes read back in full");
}

/// An app result over the card limit, moved to a cold pack before Conn's names: after the upgrade
/// `getTurnItem` answers the whole result under the key its card reads.
#[tokio::test]
async fn an_app_result_in_a_cold_pack_from_before_the_rename_hydrates_under_the_current_key() {
    let db = TempDb::new("cold-output-former-app");
    let turns = db.0.join("turns-v3.sqlite");
    let store = crate::TurnStore::open(&turns).unwrap();
    let (engine, stream, tx, _) = session(&db, Some(store)).await;
    drop((stream, tx, engine));

    let app = json!({"attachmentId": "a1", "server": "weather", "tool": "show", "resourceUri": "ui://weather"});
    let result = json!({"structuredContent": {"rows": "r".repeat(300 * 1024)}});
    let whole = json!({"connMcpApp": app, "result": result});
    let mut item = json!({"id": ITEM, "threadId": "t1", "type": "dynamic_tool", "status": "completed",
        "toolName": "weather.show", "input": {}, "output": whole});
    let mut cold = crate::tool_tiering::tier_turn_item_payload(&mut item);
    assert_eq!(cold.len(), 1, "over the card limit");
    let former = |text: &str| text.replace("connMcpApp", "t3McpApp");
    cold[0].raw_json_bytes =
        former(std::str::from_utf8(&cold[0].raw_json_bytes).unwrap()).into_bytes();
    let day = crate::ColdPackStore::utc_day_from_ms(1_780_000_000_000);
    {
        let store = crate::TurnStore::open(&turns).unwrap();
        store
            .store_cold_fields("t1", ITEM, &day, 1_780_000_000_000, &cold)
            .unwrap();
    }
    rusqlite::Connection::open(&turns)
        .unwrap()
        .execute_batch("PRAGMA user_version = 0")
        .unwrap();
    let conn = rusqlite::Connection::open(db.path()).unwrap();
    conn.execute(
        "INSERT INTO entities (thread_id, kind, id, first_seq, seq, ordinal, body)
         VALUES ('t1', 'turnItems', ?1, 900, 900, 900, ?2)",
        [ITEM, &former(&item.to_string())],
    )
    .unwrap();
    conn.execute_batch("PRAGMA user_version = 6").unwrap();
    drop(conn);

    let (engine, _) = open(&db);
    let store = crate::TurnStore::open(&turns).unwrap();
    engine.attach_turn_hub(Arc::new(crate::ThreadActorHub::new(Arc::new(store))));
    let read = read_item(&engine).await;
    assert_eq!(read["output"], whole);
    let (kept, version): (String, i64) = rusqlite::Connection::open(&turns)
        .unwrap()
        .query_row(
            "SELECT pack_day, (SELECT user_version FROM pragma_user_version) FROM cold_output_refs",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        (kept, version),
        (day, 2),
        "the output keeps its retention day"
    );
}
