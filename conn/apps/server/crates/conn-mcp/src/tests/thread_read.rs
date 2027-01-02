//! Parity and contract tests for bounded `conn_thread_read`: compares every page shape against
//! the full-projection reference algorithm across callers, views, bounds, UTF-16 pagination,
//! directional byte budgets, forks, rollbacks, pending requests, chip fallback and errors.

use super::*;
use crate::view;

const REF_READ_RESULT_MAX_BYTES: usize = 30_000;
const REF_MESSAGE_VIEW_TYPES: [&str; 3] = ["user_message", "assistant_message", "proposed_plan"];

/// Reference `conn_thread_read` computed directly from a full `get_thread_projection`, matching
/// the pre-optimization wire semantics.
fn read_from_full_projection(
    service: &McpService,
    caller: &Caller,
    projection: &Value,
    args: &Value,
) -> Value {
    let view_name = args["view"].as_str().unwrap_or("messages");
    let limit = args["limit"].as_u64().map_or(10, |l| l.min(100) as usize);
    let max_chars = args["maxCharsPerItem"]
        .as_u64()
        .map_or(500, |m| m.min(20_000) as usize);
    let run_limit = args["runLimit"].as_u64().map_or(10, |r| r.min(50) as usize);
    let after = args.get("afterPosition").and_then(Value::as_i64);
    let before = args.get("beforePosition").and_then(Value::as_u64);
    let item_id = args.get("itemId").and_then(Value::as_str);
    let caller_is_thread = matches!(caller, Caller::Thread(_));
    let newest_first =
        before.is_some() || (after.is_none() && item_id.is_none() && caller_is_thread);

    let rows: Vec<&Value> = projection["visibleTurnItems"]
        .as_array()
        .map(|r| r.iter().collect())
        .unwrap_or_default();
    let in_view = |row: &&Value| {
        view_name == "activity"
            || REF_MESSAGE_VIEW_TYPES.contains(&row["item"]["type"].as_str().unwrap_or(""))
    };
    let position = |row: &Value| row["position"].as_i64().unwrap_or(0);
    let (page, mut has_more, has_earlier): (Vec<&Value>, bool, bool) = if let Some(item) = item_id {
        let found: Vec<&Value> = rows
            .iter()
            .copied()
            .filter(|r| r["sourceItemId"] == item)
            .collect();
        (found, false, false)
    } else if newest_first {
        let matching: Vec<&Value> = rows
            .iter()
            .copied()
            .filter(in_view)
            .filter(|r| before.is_none_or(|b| position(r) < b as i64))
            .filter(|r| after.is_none_or(|a| position(r) > a))
            .collect();
        let start = matching.len().saturating_sub(limit);
        (matching[start..].to_vec(), false, start > 0)
    } else {
        let after = after.unwrap_or(-1);
        let matching: Vec<&Value> = rows
            .iter()
            .copied()
            .filter(in_view)
            .filter(|r| position(r) > after)
            .collect();
        let earlier = rows
            .iter()
            .copied()
            .filter(in_view)
            .any(|r| position(r) <= after);
        (
            matching.iter().copied().take(limit).collect(),
            matching.len() > limit,
            earlier,
        )
    };
    let messages: &[Value] = projection["messages"].as_array().map_or(&[], Vec::as_slice);
    let offset = if item_id.is_some() {
        args["textOffset"].as_u64().unwrap_or(0) as usize
    } else {
        0
    };
    let page_kind = if after.is_none() && before.is_none() && item_id.is_none() {
        view::Page::First
    } else {
        view::Page::Later
    };
    let mut thread = view::thread_detail(
        &service.config,
        caller,
        projection,
        &crate::time::now_iso(),
        page_kind,
        None,
    );
    let asked = |request: &Value| {
        request["kind"] != "user_input"
            || projection["turnItems"].as_array().is_some_and(|items| {
                items
                    .iter()
                    .any(|i| i["type"] == "user_input_request" && i["requestId"] == request["id"])
            })
    };
    let waits = |request: &Value| {
        projection["turnItems"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|i| {
                ["user_input_request", "approval_request"]
                    .contains(&i["type"].as_str().unwrap_or_default())
                    && i["requestId"] == request["id"]
            })
            .and_then(|i| i["runId"].as_str().map(str::to_owned))
            .or_else(|| {
                view::active_run(projection)?["id"]
                    .as_str()
                    .map(str::to_owned)
            })
    };
    thread["pendingRequests"] = projection["runtimeRequests"]
        .as_array()
        .map_or_else(Vec::new, |requests| {
            requests
                .iter()
                .filter(|r| r["status"] == "pending" && asked(r))
                .map(|r| match waits(r) {
                    // No run of these threads goes on with another's work.
                    Some(run) => json!({"requestId": r["id"], "kind": r["kind"], "runId": run,
                        "workRunId": run}),
                    None => json!({"requestId": r["id"], "kind": r["kind"]}),
                })
                .collect()
        })
        .into();
    let turns = projection["providerTurns"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut runs: Vec<&Value> = projection["runs"]
        .as_array()
        .map(|r| r.iter().collect())
        .unwrap_or_default();
    runs.sort_by_key(|run| std::cmp::Reverse(run["ordinal"].as_u64().unwrap_or(0)));
    let recent_runs: Vec<Value> = runs
        .into_iter()
        .take(run_limit)
        .map(|run| view::thread_run(turns, run))
        .collect();

    let mut empty = json!({"thread": thread, "recentRuns": recent_runs});
    empty["nextPosition"] = Value::Null;
    empty["hasMore"] = json!(false);
    empty["earlierPosition"] = Value::Null;
    empty["items"] = json!([]);
    let budget = REF_READ_RESULT_MAX_BYTES
        .saturating_sub(view::json_bytes(&empty))
        .max(REF_READ_RESULT_MAX_BYTES / 2);
    let ordered: Vec<&Value> = if newest_first {
        page.iter().rev().copied().collect()
    } else {
        page.clone()
    };
    let mut items: Vec<Value> = Vec::new();
    let mut bytes = 0;
    for row in ordered {
        let item = view::timeline_item(row, messages, max_chars, offset);
        bytes += view::json_bytes(&item) + usize::from(!items.is_empty());
        if bytes <= budget {
            items.push(item);
            continue;
        }
        if items.is_empty() {
            items.push(view::timeline_item_within(
                row, messages, max_chars, offset, budget,
            ));
        }
        break;
    }
    let start = if newest_first {
        items.reverse();
        page.len().saturating_sub(items.len())
    } else {
        0
    };
    if !newest_first && items.len() < page.len() {
        has_more = true;
    }
    let earlier = (has_earlier || start > 0)
        .then(|| items.first().map(|i| i["position"].clone()))
        .flatten();
    json!({
        "thread": thread,
        "recentRuns": recent_runs,
        "nextPosition": items.last().map_or(Value::Null, |i| i["position"].clone()),
        "hasMore": has_more,
        "earlierPosition": earlier,
        "items": items,
    })
}

async fn assert_parity(
    f: &Fixture,
    caller_client: &mut Client<'_>,
    real_thread: &str,
    args: Value,
) {
    let actual = caller_client.ok("conn_thread_read", args.clone()).await;
    let projection = f
        .service
        .config
        .engine
        .get_thread_projection(real_thread.into())
        .await
        .unwrap();
    let expected = read_from_full_projection(&f.service, &caller_client.caller, &projection, &args);
    assert_eq!(actual, expected, "mismatch for args {args}");
}

fn seed_rich_threads(f: &Fixture) {
    let pid = project_id();
    let db = rusqlite::Connection::open(f.dir.join("engine.sqlite")).unwrap();
    let tx = db.unchecked_transaction().unwrap();

    let anc_thread = json!({
        "id": "anc",
        "projectId": pid,
        "title": "Deleted Ancestor",
        "createdBy": "user",
        "creationSource": "web",
        "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-5-5"},
        "runtimeMode": "full-access",
        "interactionMode": "default",
        "branch": null,
        "worktreePath": null,
        "lineage": {"parentThreadId": null, "relationshipToParent": null, "rootThreadId": "anc", "sideChat": false},
        "archivedAt": null,
        "deletedAt": "2026-03-15T00:00:00.000Z",
        "settledOverride": null,
        "settledAt": null,
        "snoozedUntil": null,
        "pinnedAt": null,
        "createdAt": "2026-03-01T00:00:00.000Z",
    });
    let pull_requests = json!([
        {
            "host": "github.com",
            "repository": "hardimpactdev/orbit",
            "number": 101,
            "url": "https://github.com/hardimpactdev/orbit/pull/101",
            "source": "agent",
            "linkedAt": "2026-03-20T00:00:00.000Z",
            "snapshot": {"state": "open", "updatedAt": "2026-03-21T00:00:00.000Z"},
            "watch": {"startedAt": "2026-03-20T00:00:00.000Z"}
        },
        {
            "host": "github.com",
            "repository": "hardimpactdev/orbit",
            "number": 102,
            "url": "https://github.com/hardimpactdev/orbit/pull/102",
            "source": "agent",
            "linkedAt": "2026-03-22T00:00:00.000Z",
            "snapshot": {"state": "merged", "updatedAt": "2026-03-22T00:00:00.000Z"}
        },
        {
            "host": "github.com",
            "repository": "hardimpactdev/orbit",
            "number": 103,
            "url": "https://github.com/hardimpactdev/orbit/pull/103",
            "source": "stack-dismissed",
            "linkedAt": "2026-03-23T00:00:00.000Z",
            "snapshot": {"state": "open"}
        }
    ]);
    let fork_thread = json!({
        "id": "fork-1",
        "projectId": pid,
        "title": "Forked Thread",
        "createdBy": "agent",
        "creationSource": "mcp",
        "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-5-5"},
        "runtimeMode": "full-access",
        "interactionMode": "default",
        "branch": "fix/demo",
        "worktreePath": "/tmp/wt",
        "forkedFrom": {"type": "run", "threadId": "anc", "runId": "r-anc-2"},
        "lineage": {"parentThreadId": "anc", "relationshipToParent": "fork", "rootThreadId": "anc", "sideChat": false},
        "titleRegeneration": {"requestId": "tr-1", "startedAt": "2026-04-01T00:00:00.000Z"},
        "lastTitleRegeneration": {"requestId": "tr-0", "status": "renamed", "completedAt": "2026-03-31T00:00:00.000Z"},
        "orbitProject": {"id": 85, "slug": "mini"},
        "pullRequests": pull_requests,
        "archivedAt": null,
        "deletedAt": null,
        "settledOverride": null,
        "settledAt": null,
        "snoozedUntil": "2099-01-01T00:00:00.000Z",
        "pinnedAt": "2026-03-25T00:00:00.000Z",
        "createdAt": "2026-03-10T00:00:00.000Z",
    });
    let side_thread = json!({
        "id": "side-1",
        "projectId": pid,
        "title": "Side Chat",
        "createdBy": "user",
        "creationSource": "web",
        "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-5-5"},
        "runtimeMode": "full-access",
        "interactionMode": "default",
        "branch": null,
        "worktreePath": null,
        "forkedFrom": {"type": "run", "threadId": "anc", "runId": "r-anc-2"},
        "lineage": {"parentThreadId": "anc", "relationshipToParent": "fork", "rootThreadId": "anc", "sideChat": true},
        "archivedAt": null,
        "deletedAt": null,
        "settledOverride": null,
        "settledAt": null,
        "snoozedUntil": null,
        "pinnedAt": null,
        "createdAt": "2026-03-10T00:00:00.000Z",
    });
    let literal_chip_thread = json!({
        "id": "thread_fork-1",
        "projectId": pid,
        "title": "Literal Prefixed Thread",
        "createdBy": "user",
        "creationSource": "web",
        "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-5-5"},
        "runtimeMode": "full-access",
        "interactionMode": "default",
        "branch": null,
        "worktreePath": null,
        "lineage": {"parentThreadId": null, "relationshipToParent": null, "rootThreadId": "thread_fork-1", "sideChat": false},
        "archivedAt": null,
        "deletedAt": null,
        "settledOverride": null,
        "settledAt": null,
        "snoozedUntil": null,
        "pinnedAt": null,
        "createdAt": "2026-03-11T00:00:00.000Z",
    });

    for (id, deleted, body) in [
        ("anc", 1, anc_thread),
        ("fork-1", 0, fork_thread),
        ("side-1", 0, side_thread),
        ("thread_fork-1", 0, literal_chip_thread),
    ] {
        tx.execute(
            "INSERT INTO threads (id, project_id, deleted, activity_at, thread)
             VALUES (?1, ?2, ?3, '2026-04-01T00:00:00.000Z', ?4)",
            rusqlite::params![id, pid, deleted, body.to_string()],
        )
        .unwrap();
    }

    let mut ins = tx
        .prepare("INSERT INTO entities VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?6)")
        .unwrap();
    let mut seq = 100_i64;
    let mut add = |thread: &str, kind: &str, id: &str, ordinal: Option<i64>, body: Value| {
        seq += 1;
        ins.execute(rusqlite::params![
            thread,
            kind,
            id,
            seq,
            ordinal,
            body.to_string()
        ])
        .unwrap();
    };

    // Ancestor runs & items: r-anc-1 rolled back before fork; r-anc-2 rolled back AFTER fork
    // (still inherited!); r-anc-3 after fork cutoff.
    add(
        "anc",
        "runs",
        "r-anc-1",
        Some(1),
        json!({"id":"r-anc-1","ordinal":1,"status":"rolled_back","completedAt":"2026-03-05T00:00:00.000Z"}),
    );
    add(
        "anc",
        "runs",
        "r-anc-2",
        Some(2),
        json!({"id":"r-anc-2","ordinal":2,"status":"rolled_back","completedAt":"2026-03-20T00:00:00.000Z"}),
    );
    add(
        "anc",
        "runs",
        "r-anc-3",
        Some(3),
        json!({"id":"r-anc-3","ordinal":3,"status":"completed"}),
    );
    add(
        "anc",
        "turnItems",
        "anc-hidden",
        Some(1),
        json!({"id":"anc-hidden","threadId":"anc","ordinal":1,"runId":"r-anc-1","type":"user_message","status":"completed","text":"rolled back before fork","updatedAt":"2026-03-01T00:00:00.000Z"}),
    );
    add(
        "anc",
        "turnItems",
        "anc-user",
        Some(2),
        json!({"id":"anc-user","threadId":"anc","ordinal":2,"runId":"r-anc-2","type":"user_message","messageId":"anc-msg-1","status":"completed","title":null,"text":"inherited prompt 😀😀😀","updatedAt":"2026-03-02T00:00:00.000Z"}),
    );
    add(
        "anc",
        "turnItems",
        "anc-tool",
        Some(3),
        json!({"id":"anc-tool","threadId":"anc","ordinal":3,"runId":"r-anc-2","type":"command_execution","status":"completed","title":"ls","input":"ls","output":"a\nb","updatedAt":"2026-03-02T00:00:01.000Z"}),
    );
    add(
        "anc",
        "turnItems",
        "anc-after",
        Some(4),
        json!({"id":"anc-after","threadId":"anc","ordinal":4,"runId":"r-anc-3","type":"assistant_message","status":"completed","text":"after cutoff","updatedAt":"2026-03-03T00:00:00.000Z"}),
    );
    add(
        "anc",
        "messages",
        "anc-msg-1",
        None,
        json!({"id":"anc-msg-1","createdBy":"user","creationSource":"web","text":"inherited prompt 😀😀😀"}),
    );

    // Fork runs: rolled back, active running (with executedModel), newer queued.
    add(
        "fork-1",
        "runs",
        "r-1",
        Some(1),
        json!({
            "id":"r-1","ordinal":1,"status":"rolled_back","activeAttemptId":null,
            "modelSelection":{"instanceId":"claudeAgent","model":"claude-haiku-5-5"},
            "requestedAt":"2026-03-10T00:01:00.000Z","startedAt":null,"completedAt":"2026-03-10T00:02:00.000Z"
        }),
    );
    add(
        "fork-1",
        "runs",
        "r-2",
        Some(2),
        json!({
            "id":"r-2","ordinal":2,"status":"running","activeAttemptId":"att-2",
            "modelSelection":{"instanceId":"claudeAgent","model":"claude-haiku-5-5"},
            "requestedAt":"2026-03-10T00:03:00.000Z","startedAt":"2026-03-10T00:03:01.000Z","completedAt":null
        }),
    );
    add(
        "fork-1",
        "runs",
        "r-3",
        Some(3),
        json!({
            "id":"r-3","ordinal":3,"status":"queued","activeAttemptId":null,
            "modelSelection":{"instanceId":"claudeAgent","model":"claude-haiku-5-5"},
            "requestedAt":"2026-03-10T00:04:00.000Z","startedAt":null,"completedAt":null
        }),
    );
    add(
        "fork-1",
        "providerTurns",
        "pt-1",
        None,
        json!({"id":"pt-1","runAttemptId":"att-2","ordinal":1,"model":"model-old"}),
    );
    add(
        "fork-1",
        "providerTurns",
        "pt-2",
        None,
        json!({"id":"pt-2","runAttemptId":"att-2","ordinal":2,"model":"model-executed"}),
    );
    add(
        "fork-1",
        "runtimeRequests",
        "req-ask-ready",
        None,
        json!({"id":"req-ask-ready","status":"pending","kind":"user_input"}),
    );
    add(
        "fork-1",
        "runtimeRequests",
        "req-ask-missing",
        None,
        json!({"id":"req-ask-missing","status":"pending","kind":"user_input"}),
    );
    add(
        "fork-1",
        "runtimeRequests",
        "req-approval",
        None,
        json!({"id":"req-approval","status":"pending","kind":"approval"}),
    );
    add(
        "fork-1",
        "runtimeRequests",
        "req-done",
        None,
        json!({"id":"req-done","status":"resolved","kind":"approval"}),
    );

    // Fork turnItems & messages (including proposed_plan, UTF-16 emoji, senderThreadId, rolled_back, queued).
    add(
        "fork-1",
        "turnItems",
        "f-rolled",
        Some(1),
        json!({"id":"f-rolled","threadId":"fork-1","ordinal":1,"runId":"r-1","type":"user_message","status":"completed","text":"rolled","updatedAt":"2026-03-10T00:01:00.000Z"}),
    );
    add(
        "fork-1",
        "turnItems",
        "f-user",
        Some(2),
        json!({"id":"f-user","threadId":"fork-1","ordinal":2,"runId":"r-2","type":"user_message","messageId":"m-user","status":"completed","title":null,"text":"hello 😀😀😀 world","updatedAt":"2026-03-10T00:03:00.000Z"}),
    );
    add(
        "fork-1",
        "messages",
        "m-user",
        None,
        json!({"id":"m-user","createdBy":"agent","creationSource":"mcp","senderThreadId":"parent-9","text":"hello 😀😀😀 world","createdAt":"2026-03-10T00:03:00.000Z"}),
    );
    add(
        "fork-1",
        "turnItems",
        "f-plan",
        Some(3),
        json!({"id":"f-plan","threadId":"fork-1","ordinal":3,"runId":"r-2","type":"proposed_plan","status":"completed","title":"Plan","markdown":"Step 1\nStep 2","updatedAt":"2026-03-10T00:03:02.000Z"}),
    );
    add(
        "fork-1",
        "turnItems",
        "f-ask",
        Some(4),
        json!({"id":"f-ask","threadId":"fork-1","ordinal":4,"runId":"r-2","type":"user_input_request","requestId":"req-ask-ready","status":"pending","title":"Question","questions":[{"id":"q1","question":"Pick?"}],"updatedAt":"2026-03-10T00:03:03.000Z"}),
    );
    add(
        "fork-1",
        "turnItems",
        "f-queued",
        Some(5),
        json!({"id":"f-queued","threadId":"fork-1","ordinal":5,"runId":"r-3","type":"user_message","inputIntent":"queued_turn","status":"pending","text":"queued","updatedAt":"2026-03-10T00:04:00.000Z"}),
    );
    add(
        "fork-1",
        "turnItems",
        "f-assistant",
        Some(6),
        json!({"id":"f-assistant","threadId":"fork-1","ordinal":6,"runId":"r-2","type":"assistant_message","messageId":"m-assistant","status":"completed","title":null,"text":"final answer","updatedAt":"2026-03-10T00:05:00.000Z"}),
    );
    add(
        "fork-1",
        "messages",
        "m-assistant",
        None,
        json!({"id":"m-assistant","createdBy":"agent","creationSource":"provider","text":"final answer","createdAt":"2026-03-10T00:05:00.000Z"}),
    );

    // Side chat: single local item, does not inherit anc.
    add(
        "side-1",
        "turnItems",
        "side-msg",
        Some(1),
        json!({"id":"side-msg","threadId":"side-1","ordinal":1,"runId":null,"type":"user_message","status":"completed","title":null,"text":"side only","updatedAt":"2026-03-10T00:00:00.000Z"}),
    );

    // Literal `thread_fork-1` thread to prove chip fallback never overrides an exact match.
    add(
        "thread_fork-1",
        "turnItems",
        "lit-msg",
        Some(1),
        json!({"id":"lit-msg","threadId":"thread_fork-1","ordinal":1,"runId":null,"type":"user_message","status":"completed","title":null,"text":"literal chip id","updatedAt":"2026-03-11T00:00:00.000Z"}),
    );

    drop(ins);
    tx.commit().unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn bounded_thread_read_matches_full_projection_across_all_modes() {
    let f = fixture("bounded-read-parity");
    seed_rich_threads(&f);

    let db = rusqlite::Connection::open(f.dir.join("engine.sqlite")).unwrap();
    let count_rows = |table: &str| -> i64 {
        db.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    };
    let events_before = count_rows("events");
    let receipts_before = count_rows("receipts");

    let mut ext = Client::open(&f.service, client(false)).await;
    let mut agent = Client::open(&f.service, agent_of(&f, "fork-1")).await;

    // 1. Default page for client (oldest-first, first page with PR previews) vs thread caller
    //    (newest-first, first page with PR previews).
    assert_parity(&f, &mut ext, "fork-1", json!({"threadId": "fork-1"})).await;
    assert_parity(&f, &mut agent, "fork-1", json!({"threadId": "fork-1"})).await;

    // 2. Views, limits, exclusive bounds (afterPosition, beforePosition, both), runLimit.
    for args in [
        json!({"threadId": "fork-1", "view": "messages", "limit": 2}),
        json!({"threadId": "fork-1", "view": "activity", "limit": 2}),
        json!({"threadId": "fork-1", "view": "messages", "afterPosition": -1, "limit": 2}),
        json!({"threadId": "fork-1", "view": "messages", "afterPosition": 0, "limit": 2}),
        json!({"threadId": "fork-1", "view": "messages", "beforePosition": 6, "limit": 2}),
        json!({"threadId": "fork-1", "view": "messages", "afterPosition": 0, "beforePosition": 6, "limit": 10}),
        json!({"threadId": "fork-1", "view": "activity", "afterPosition": 1, "beforePosition": 5, "limit": 1}),
        json!({"threadId": "fork-1", "view": "activity", "beforePosition": 0, "limit": 5}),
        json!({"threadId": "fork-1", "view": "messages", "runLimit": 1}),
        json!({"threadId": "fork-1", "view": "messages", "runLimit": 50}),
    ] {
        assert_parity(&f, &mut ext, "fork-1", args.clone()).await;
        assert_parity(&f, &mut agent, "fork-1", args).await;
    }

    // 3. itemId bypasses view/bounds/limit (including inherited tool row, fork marker, and
    //    UTF-16 surrogate pair textOffset).
    for args in [
        json!({"threadId": "fork-1", "view": "messages", "itemId": "anc-tool"}),
        json!({"threadId": "fork-1", "view": "messages", "itemId": "turn-item:fork:fork-1"}),
        json!({"threadId": "fork-1", "view": "messages", "itemId": "f-user", "maxCharsPerItem": 7, "textOffset": 0}),
        json!({"threadId": "fork-1", "view": "messages", "itemId": "f-user", "maxCharsPerItem": 3, "textOffset": 6}),
        json!({"threadId": "fork-1", "view": "messages", "itemId": "f-user", "maxCharsPerItem": 3, "textOffset": 8}),
        json!({"threadId": "fork-1", "view": "messages", "itemId": "missing-item"}),
    ] {
        assert_parity(&f, &mut ext, "fork-1", args.clone()).await;
        assert_parity(&f, &mut agent, "fork-1", args).await;
    }

    // 4. Side chat does not inherit ancestor history; chip fallback resolves `thread_side-1`
    //    to `side-1`, while `thread_fork-1` resolves to the literal thread `thread_fork-1`.
    assert_parity(&f, &mut ext, "side-1", json!({"threadId": "side-1"})).await;
    assert_parity(&f, &mut ext, "side-1", json!({"threadId": "thread_side-1"})).await;
    assert_parity(
        &f,
        &mut ext,
        "thread_fork-1",
        json!({"threadId": "thread_fork-1"}),
    )
    .await;

    // 5. Deleted or missing threads return `thread_not_found` with the requested id.
    for missing in ["anc", "nope", "thread_nope"] {
        let (code, message) = ext
            .failure("conn_thread_read", json!({"threadId": missing}))
            .await;
        assert_eq!(code, "thread_not_found", "{missing}: {message}");
        assert!(
            message.contains(missing),
            "error should name requested id {missing}: {message}"
        );
    }

    // 6. Read-only guarantee: no events or receipts written.
    assert_eq!(count_rows("events"), events_before);
    assert_eq!(count_rows("receipts"), receipts_before);
}

#[tokio::test(flavor = "current_thread")]
async fn bounded_thread_read_preserves_directional_budget_and_oversized_first_progress() {
    let f = fixture("bounded-read-budget");
    let pid = project_id();
    let db = rusqlite::Connection::open(f.dir.join("engine.sqlite")).unwrap();
    let tx = db.unchecked_transaction().unwrap();
    let thread = json!({
        "id": "budget-t",
        "projectId": pid,
        "title": "Budget Test",
        "createdBy": "user",
        "creationSource": "web",
        "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-5-5"},
        "runtimeMode": "full-access",
        "interactionMode": "default",
        "branch": null,
        "worktreePath": null,
        "lineage": {"parentThreadId": null, "relationshipToParent": null, "rootThreadId": "budget-t", "sideChat": false},
        "archivedAt": null,
        "deletedAt": null,
        "settledOverride": null,
        "settledAt": null,
        "snoozedUntil": null,
        "pinnedAt": null,
        "createdAt": "2026-04-01T00:00:00.000Z",
    });
    tx.execute(
        "INSERT INTO threads (id, project_id, deleted, activity_at, thread)
         VALUES ('budget-t', ?1, 0, '2026-04-01T00:00:00.000Z', ?2)",
        rusqlite::params![pid, thread.to_string()],
    )
    .unwrap();
    let mut ins = tx
        .prepare("INSERT INTO entities VALUES ('budget-t', 'turnItems', ?1, ?2, ?2, ?3, ?4)")
        .unwrap();
    // 6 messages of ~12 KB each (with maxCharsPerItem=20000, ~2 fit in the 30 KB budget),
    // plus one oversized item with a huge title + 20k CJK chars (~60 KB UTF-8).
    let medium = "a".repeat(12_000);
    for n in 0..6_i64 {
        let id = format!("m-{n}");
        let body = json!({
            "id": id,
            "threadId": "budget-t",
            "ordinal": n,
            "runId": null,
            "type": "assistant_message",
            "status": "completed",
            "title": format!("Item {n}"),
            "text": medium,
            "updatedAt": "2026-04-01T00:00:00.000Z",
        });
        ins.execute(rusqlite::params![id, n + 1, n, body.to_string()])
            .unwrap();
    }
    let huge = json!({
        "id": "m-huge",
        "threadId": "budget-t",
        "ordinal": 6,
        "runId": null,
        "type": "assistant_message",
        "status": "completed",
        "title": "漢".repeat(12_000),
        "text": "漢".repeat(18_000),
        "updatedAt": "2026-04-01T00:00:00.000Z",
    });
    ins.execute(rusqlite::params!["m-huge", 7, 6, huge.to_string()])
        .unwrap();
    drop(ins);
    tx.commit().unwrap();

    let mut ext = Client::open(&f.service, client(false)).await;
    let mut agent = Client::open(&f.service, agent_of(&f, "budget-t")).await;

    // Oldest-first budget trim sets hasMore=true and matches full projection.
    assert_parity(
        &f,
        &mut ext,
        "budget-t",
        json!({"threadId": "budget-t", "limit": 6, "maxCharsPerItem": 20_000}),
    )
    .await;

    // Newest-first budget trim packs from the newest end backward and sets earlierPosition.
    assert_parity(
        &f,
        &mut agent,
        "budget-t",
        json!({"threadId": "budget-t", "beforePosition": 6, "limit": 6, "maxCharsPerItem": 20_000}),
    )
    .await;

    // Oversized first item still makes progress by cutting title & text to fit the 30 KB budget.
    assert_parity(
        &f,
        &mut agent,
        "budget-t",
        json!({"threadId": "budget-t", "limit": 6, "maxCharsPerItem": 20_000}),
    )
    .await;
    assert_parity(
        &f,
        &mut ext,
        "budget-t",
        json!({"threadId": "budget-t", "itemId": "m-huge", "maxCharsPerItem": 20_000}),
    )
    .await;
}
