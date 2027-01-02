//! The outbox against a fake server that keeps a receipt per `commandId`, as Conn Server does.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use conn_client::ClientError;
use serde_json::{Value, json};

use super::*;

const TIMEOUT: Duration = Duration::from_secs(5);

fn ok<T, E: std::fmt::Debug>(result: Result<T, E>) -> T {
    result.unwrap_or_else(|err| panic!("{err:?}"))
}

/// What the fake server does with the next dispatch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Mode {
    #[default]
    Answer,
    /// Unreachable: nothing arrives.
    Offline,
    /// Commits the message, then the reply is lost.
    LoseReply,
    /// Refuses the command.
    Refuse,
    /// Refuses it for a voice call on the thread, and keeps no receipt.
    InCall,
}

#[derive(Default)]
struct FakeServer {
    mode: Mutex<Mode>,
    /// `commandId` → the stored answer, as Conn Server's command receipts.
    receipts: Mutex<HashMap<String, Result<Value, String>>>,
    /// Messages in the order the server committed them: (thread, messageId, text, dispatch mode).
    committed: Mutex<Vec<(String, String, String, String)>>,
    /// Every dispatch that reached the server, repeats included.
    calls: Mutex<usize>,
    uploads: Mutex<Vec<String>>,
}

impl FakeServer {
    fn set(&self, mode: Mode) {
        *self
            .mode
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = mode;
    }

    fn committed(&self) -> Vec<(String, String, String, String)> {
        self.committed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn texts(&self) -> Vec<String> {
        self.committed()
            .into_iter()
            .map(|(_, _, text, _)| text)
            .collect()
    }

    fn calls(&self) -> usize {
        *self
            .calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Transport for FakeServer {
    fn dispatch(
        &self,
        command: conn_contract::OrchestrationV2Command,
    ) -> impl std::future::Future<Output = Result<Value, ClientError>> + Send {
        let mode = *self
            .mode
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let json = conn_contract::to_json(&command);
        let result = (|| {
            if mode == Mode::Offline {
                return Err(ClientError::Connection("offline".into()));
            }
            *self
                .calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) += 1;
            if mode == Mode::InCall {
                return Err(ClientError::Rpc(json!([{"_tag": "Fail", "error": {
                    "_tag": "OrchestrationV2DispatchCommandError",
                    "message": "This thread is in a voice call.",
                    "cause": {"_tag": "OrchestrationThreadInVoiceCallError",
                        "threadId": json["threadId"], "retryable": true},
                }}])));
            }
            let command_id = json["commandId"].as_str().unwrap_or_default().to_owned();
            let mut receipts = self
                .receipts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let answer = receipts
                .entry(command_id)
                .or_insert_with(|| {
                    if mode == Mode::Refuse {
                        return Err("thread archived".to_owned());
                    }
                    self.committed
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push((
                            json["threadId"].as_str().unwrap_or_default().to_owned(),
                            json["messageId"].as_str().unwrap_or_default().to_owned(),
                            json["text"].as_str().unwrap_or_default().to_owned(),
                            json["dispatchMode"]["type"]
                                .as_str()
                                .unwrap_or_default()
                                .to_owned(),
                        ));
                    Ok(json!({"sequence": 1}))
                })
                .clone();
            if mode == Mode::LoseReply {
                return Err(ClientError::Connection("connection closed".into()));
            }
            answer.map_err(|err| ClientError::Rpc(json!(err)))
        })();
        std::future::ready(result)
    }

    fn upload(
        &self,
        file: &OutboxFile,
    ) -> impl std::future::Future<Output = Result<conn_contract::ChatAttachment, UploadFailure>> + Send
    {
        let result = match file {
            OutboxFile::Local {
                path,
                name,
                mime_type,
                size_bytes,
            } => {
                if std::path::Path::new(path).exists() {
                    self.uploads
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(name.clone());
                    Ok(attachment(
                        &format!("up-{name}"),
                        name,
                        mime_type,
                        *size_bytes,
                    ))
                } else {
                    Err(UploadFailure::Unavailable("the file is gone".to_owned()))
                }
            }
            OutboxFile::Uploaded { .. } => Err(UploadFailure::Unavailable("already".to_owned())),
        };
        std::future::ready(result)
    }
}

fn attachment(id: &str, name: &str, mime: &str, size: i64) -> conn_contract::ChatAttachment {
    ok(conn_contract::from_json(json!({
        "type": "file", "id": id, "name": name, "mimeType": mime, "sizeBytes": size,
    })))
}

fn scope(account: &str, env: &str) -> OutboxScope {
    OutboxScope::new(account, env)
}

fn message(thread: &str, text: &str) -> NewMessage {
    NewMessage {
        thread_id: thread.to_owned(),
        text: text.to_owned(),
        files: Vec::new(),
        intent: SendIntent::Auto,
        ids: None,
    }
}

async fn open(path: &std::path::Path, scope: OutboxScope) -> Outbox {
    ok(Outbox::open(path, scope).await)
}

/// Delivers every ready entry until nothing more goes, as the apps' loops do on reconnect.
async fn drain(outbox: &Outbox, server: &FakeServer) {
    for _ in 0..32 {
        let ready = ok(outbox.ready(i64::MAX, |_| true).await);
        if ready.is_empty() {
            return;
        }
        for entry in ready {
            ok(deliver(
                outbox,
                &entry.message_id,
                &TurnState::default(),
                server,
                TIMEOUT,
            )
            .await);
        }
    }
}

/// Removes accepted entries, as the thread's own rows arriving would.
async fn echo(outbox: &Outbox, server: &FakeServer) {
    for (thread, message_id, _, _) in server.committed() {
        ok(outbox.reconcile(&thread, [message_id.as_str()]).await);
    }
}

#[tokio::test]
async fn offline_sends_with_edit_and_cancel_survive_a_restart_and_arrive_once_in_order() {
    let dir = ok(tempfile::tempdir());
    let path = dir.path().join("local.sqlite3");
    let server = FakeServer::default();
    server.set(Mode::Offline);
    {
        let outbox = open(&path, scope("acct", "env")).await;
        let a = ok(outbox.enqueue(message("t-1", "first")).await);
        let b = ok(outbox.enqueue(message("t-1", "second")).await);
        let c = ok(outbox.enqueue(message("t-1", "third")).await);
        let d = ok(outbox.enqueue(message("t-1", "fourth")).await);
        // Offline: the first goes and fails without an answer, the rest wait behind it.
        drain(&outbox, &server).await;
        let listed = ok(outbox.list().await);
        assert_eq!(listed.len(), 4);
        assert_eq!(listed[0].state, OutboxState::Retrying);
        assert!(listed[1..].iter().all(|e| e.state == OutboxState::Pending));

        // The first may have landed: it cannot change any more.
        assert!(matches!(
            outbox.edit(&a.message_id, "changed", None).await,
            Err(OutboxError::InFlight)
        ));
        assert!(matches!(
            outbox.cancel(&a.message_id).await,
            Err(OutboxError::InFlight)
        ));
        // The others never left: an edit keeps their ids and place, a cancel removes them.
        let edited = ok(outbox.edit(&b.message_id, "second, edited", None).await);
        assert_eq!(edited.message_id, b.message_id);
        assert_eq!(edited.position, b.position);
        ok(outbox.cancel(&c.message_id).await);
        assert!(matches!(
            outbox.cancel(&c.message_id).await,
            Err(OutboxError::Missing)
        ));
        let _ = d;
        // The process dies here: its connection closes without a goodbye.
        outbox.pool.close().await;
    }
    // Cold start on the same file.
    let outbox = open(&path, scope("acct", "env")).await;
    ok(outbox.recover().await);
    let listed = ok(outbox.list().await);
    assert_eq!(
        listed.iter().map(|e| e.text.as_str()).collect::<Vec<_>>(),
        ["first", "second, edited", "fourth"]
    );
    server.set(Mode::Answer);
    drain(&outbox, &server).await;
    assert_eq!(server.texts(), ["first", "second, edited", "fourth"]);
    assert!(
        ok(outbox.list().await)
            .iter()
            .all(|e| e.state == OutboxState::Accepted)
    );
    echo(&outbox, &server).await;
    assert!(ok(outbox.list().await).is_empty());
    // Nothing more goes.
    drain(&outbox, &server).await;
    assert_eq!(server.committed().len(), 3);
}

#[tokio::test]
async fn a_lost_reply_after_the_server_committed_converges_on_one_message() {
    let outbox = open(std::path::Path::new(crate::db::IN_MEMORY), scope("a", "e")).await;
    let server = FakeServer::default();
    let entry = ok(outbox.enqueue(message("t", "hello")).await);
    server.set(Mode::LoseReply);
    let after = ok(deliver(
        &outbox,
        &entry.message_id,
        &TurnState::default(),
        &server,
        TIMEOUT,
    )
    .await)
    .unwrap_or_else(|| panic!("settled"));
    assert_eq!(after.state, OutboxState::Retrying);
    assert!(after.retry_at > 0, "waits before the retry");
    assert_eq!(server.committed().len(), 1, "the server has it");
    // Not due yet.
    assert!(ok(outbox.ready(after.retry_at - 1, |_| true).await).is_empty());
    server.set(Mode::Answer);
    let again = ok(outbox.ready(after.retry_at, |_| true).await);
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].command_id, entry.command_id, "same ids");
    let done = ok(deliver(
        &outbox,
        &entry.message_id,
        &TurnState::default(),
        &server,
        TIMEOUT,
    )
    .await)
    .unwrap_or_else(|| panic!("settled"));
    assert_eq!(done.state, OutboxState::Accepted);
    assert_eq!(server.calls(), 2, "sent twice");
    assert_eq!(server.committed().len(), 1, "landed once");
}

#[tokio::test]
async fn process_death_mid_send_resends_the_same_ids_after_restart() {
    let dir = ok(tempfile::tempdir());
    let path = dir.path().join("local.sqlite3");
    let server = FakeServer::default();
    let entry = {
        let outbox = open(&path, scope("a", "e")).await;
        let entry = ok(outbox.enqueue(message("t", "hello")).await);
        // Claimed and dispatched; the process dies before the answer is recorded.
        let claimed = ok(outbox.claim(&entry.message_id).await).unwrap_or_else(|| panic!("claim"));
        let command = ok(command_for(&claimed, &[], &TurnState::default()));
        ok(server.dispatch(command).await);
        outbox.pool.close().await;
        entry
    };
    let outbox = open(&path, scope("a", "e")).await;
    // Before recovery the thread waits: its head may be on the wire.
    assert!(ok(outbox.ready(i64::MAX, |_| true).await).is_empty());
    assert_eq!(ok(outbox.recover().await), 1);
    let ready = ok(outbox.ready(0, |_| true).await);
    assert_eq!(ready.len(), 1, "due at once after a restart");
    assert_eq!(ready[0].message_id, entry.message_id);
    drain(&outbox, &server).await;
    assert_eq!(server.calls(), 2);
    assert_eq!(server.committed().len(), 1);
    assert_eq!(ok(outbox.list().await)[0].state, OutboxState::Accepted);
}

/// A voice call holds the thread: nothing of the message is on the server, so it waits, can still
/// change or go away, and lands once after the call.
#[tokio::test]
async fn a_message_held_by_a_voice_call_waits_and_can_still_change() {
    let outbox = open(std::path::Path::new(crate::db::IN_MEMORY), scope("a", "e")).await;
    let server = FakeServer::default();
    server.set(Mode::InCall);
    let first = ok(outbox.enqueue(message("t", "first")).await);
    let turn = TurnState::default();
    let now = now_ms();
    for attempt in 1..=6 {
        let held = ok(deliver(&outbox, &first.message_id, &turn, &server, TIMEOUT).await)
            .unwrap_or_else(|| panic!("attempt {attempt}"));
        assert_eq!(held.state, OutboxState::Retrying);
        assert!(held.editable(), "the server has nothing of it");
        assert!(held.retry_at > now && held.retry_at <= now_ms() + HELD_RETRY_MAX_MS);
        assert_eq!(held.command_id, first.command_id);
    }
    let edited = ok(outbox.edit(&first.message_id, "changed", None).await);
    assert_ne!(edited.command_id, first.command_id, "another message");
    ok(deliver(&outbox, &edited.message_id, &turn, &server, TIMEOUT).await);
    server.set(Mode::Answer);
    let sent = ok(deliver(&outbox, &edited.message_id, &turn, &server, TIMEOUT).await);
    assert_eq!(sent.map(|entry| entry.state), Some(OutboxState::Accepted));
    assert_eq!(server.texts(), ["changed"]);

    server.set(Mode::InCall);
    let gone = ok(outbox.enqueue(message("u", "never mind")).await);
    ok(deliver(&outbox, &gone.message_id, &turn, &server, TIMEOUT).await);
    ok(outbox.cancel(&gone.message_id).await);
    server.set(Mode::Answer);
    assert!(ok(deliver(&outbox, &gone.message_id, &turn, &server, TIMEOUT).await).is_none());
    assert_eq!(server.texts(), ["changed"]);

    // Any other refusal stays final.
    server.set(Mode::Refuse);
    let refused = ok(outbox.enqueue(message("v", "archived")).await);
    let refused = ok(deliver(&outbox, &refused.message_id, &turn, &server, TIMEOUT).await);
    assert_eq!(
        refused.map(|entry| entry.state),
        Some(OutboxState::Rejected)
    );
}

#[tokio::test]
async fn the_threads_row_arriving_before_the_answer_ends_the_entry() {
    let outbox = open(std::path::Path::new(crate::db::IN_MEMORY), scope("a", "e")).await;
    let server = FakeServer::default();
    let entry = ok(outbox.enqueue(message("t", "hello")).await);
    let next = ok(outbox.enqueue(message("t", "next")).await);
    ok(outbox.claim(&entry.message_id).await).unwrap_or_else(|| panic!("claim"));
    // The subscription delivers the server's row first.
    let removed = ok(outbox.reconcile("t", [entry.message_id.as_str()]).await);
    assert_eq!(removed.len(), 1);
    // Then the answer: nothing left to settle, and no second row.
    assert!(ok(outbox.settle(&entry.message_id, Delivery::Accepted).await).is_none());
    let listed = ok(outbox.list().await);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].message_id, next.message_id);
    drain(&outbox, &server).await;
    assert_eq!(server.texts(), ["next"]);
}

#[tokio::test]
async fn a_deliberate_second_identical_message_stays_distinct_while_retries_converge() {
    let outbox = open(std::path::Path::new(crate::db::IN_MEMORY), scope("a", "e")).await;
    let server = FakeServer::default();
    let first = ok(outbox.enqueue(message("t", "same")).await);
    let second = ok(outbox.enqueue(message("t", "same")).await);
    assert_ne!(first.command_id, second.command_id);
    assert_ne!(first.message_id, second.message_id);
    server.set(Mode::LoseReply);
    drain(&outbox, &server).await;
    server.set(Mode::Answer);
    drain(&outbox, &server).await;
    drain(&outbox, &server).await;
    assert_eq!(server.texts(), ["same", "same"]);
    let ids: Vec<_> = server.committed().into_iter().map(|c| c.1).collect();
    assert_eq!(ids, [first.message_id, second.message_id]);
}

#[tokio::test]
async fn a_refusal_is_terminal_holds_its_thread_only_and_an_edit_is_a_new_message() {
    let outbox = open(std::path::Path::new(crate::db::IN_MEMORY), scope("a", "e")).await;
    let server = FakeServer::default();
    let refused = ok(outbox.enqueue(message("t-1", "refused")).await);
    let behind = ok(outbox.enqueue(message("t-1", "behind")).await);
    server.set(Mode::Refuse);
    let settled = ok(deliver(
        &outbox,
        &refused.message_id,
        &TurnState::default(),
        &server,
        TIMEOUT,
    )
    .await)
    .unwrap_or_else(|| panic!("settled"));
    assert_eq!(settled.state, OutboxState::Rejected);
    assert!(settled.error.is_some());
    server.set(Mode::Answer);
    let other = ok(outbox.enqueue(message("t-2", "other thread")).await);
    drain(&outbox, &server).await;
    assert_eq!(
        server.texts(),
        ["other thread"],
        "t-1 waits behind its refusal"
    );
    assert_eq!(
        ok(outbox.list_thread("t-1").await)[1].state,
        OutboxState::Pending
    );
    let _ = other;
    // An edit of a refused message gets new ids: the server would refuse the old ones again.
    let edited = ok(outbox.edit(&refused.message_id, "fixed", None).await);
    assert_ne!(edited.command_id, refused.command_id);
    assert_ne!(edited.message_id, refused.message_id);
    assert_eq!(edited.position, refused.position);
    drain(&outbox, &server).await;
    drain(&outbox, &server).await;
    assert_eq!(server.texts(), ["other thread", "fixed", "behind"]);
    let _ = behind;
}

#[tokio::test]
async fn a_discarded_refusal_unblocks_its_thread() {
    let outbox = open(std::path::Path::new(crate::db::IN_MEMORY), scope("a", "e")).await;
    let server = FakeServer::default();
    let refused = ok(outbox.enqueue(message("t", "refused")).await);
    ok(outbox.enqueue(message("t", "behind")).await);
    server.set(Mode::Refuse);
    drain(&outbox, &server).await;
    server.set(Mode::Answer);
    ok(outbox.cancel(&refused.message_id).await);
    drain(&outbox, &server).await;
    assert_eq!(server.texts(), ["behind"]);
}

#[tokio::test]
async fn an_unavailable_attachment_never_sends_the_message_without_it() {
    let dir = ok(tempfile::tempdir());
    let present = dir.path().join("present.png");
    ok(std::fs::write(&present, b"png"));
    let outbox = open(std::path::Path::new(crate::db::IN_MEMORY), scope("a", "e")).await;
    let server = FakeServer::default();
    let local = |path: &std::path::Path, name: &str| OutboxFile::Local {
        path: path.display().to_string(),
        name: name.to_owned(),
        mime_type: "image/png".to_owned(),
        size_bytes: 3,
    };
    let entry = ok(outbox
        .enqueue(NewMessage {
            files: vec![
                local(&present, "present.png"),
                local(&dir.path().join("gone.png"), "gone.png"),
            ],
            ..message("t", "with files")
        })
        .await);
    drain(&outbox, &server).await;
    assert_eq!(server.calls(), 0, "nothing dispatched");
    let listed = ok(outbox.list().await);
    assert_eq!(listed[0].state, OutboxState::Rejected);
    assert!(!listed[0].dispatched, "the server never saw these ids");
    assert!(
        listed[0]
            .error
            .as_deref()
            .is_some_and(|e| e.contains("gone.png"))
    );
    assert_eq!(listed[0].files.len(), 2, "the files stay as written");
    // Dropping the missing file keeps the ids (they were never used) and sends with the other.
    let edited = ok(outbox
        .edit(
            &entry.message_id,
            "with files",
            Some(&[local(&present, "present.png")]),
        )
        .await);
    assert_eq!(edited.message_id, entry.message_id);
    drain(&outbox, &server).await;
    assert_eq!(server.texts(), ["with files"]);
    let after = ok(outbox.list().await);
    assert!(
        matches!(&after[0].files[0], OutboxFile::Uploaded { .. }),
        "uploads are kept"
    );
}

#[tokio::test]
async fn another_account_or_environment_never_sees_or_sends_an_entry() {
    let dir = ok(tempfile::tempdir());
    let path = dir.path().join("local.sqlite3");
    let server = FakeServer::default();
    let mine = open(&path, scope("alice", "env-1")).await;
    let entry = ok(mine.enqueue(message("t", "alice's")).await);
    for other in [scope("bob", "env-1"), scope("alice", "env-2")] {
        let other = mine.for_scope(other);
        assert!(ok(other.list().await).is_empty());
        assert!(ok(other.ready(i64::MAX, |_| true).await).is_empty());
        assert!(ok(other.claim(&entry.message_id).await).is_none());
        assert!(matches!(
            other.cancel(&entry.message_id).await,
            Err(OutboxError::Missing)
        ));
        assert!(matches!(
            other.edit(&entry.message_id, "x", None).await,
            Err(OutboxError::Missing)
        ));
        drain(&other, &server).await;
    }
    assert_eq!(server.calls(), 0);
    drain(&mine, &server).await;
    assert_eq!(server.texts(), ["alice's"]);
}

#[tokio::test]
async fn a_cancel_after_the_claim_loses_and_a_claim_after_a_cancel_finds_nothing() {
    let outbox = open(std::path::Path::new(crate::db::IN_MEMORY), scope("a", "e")).await;
    let first = ok(outbox.enqueue(message("t", "one")).await);
    ok(outbox.claim(&first.message_id).await).unwrap_or_else(|| panic!("claim"));
    assert!(matches!(
        outbox.cancel(&first.message_id).await,
        Err(OutboxError::InFlight)
    ));
    let other = ok(outbox.enqueue(message("u", "two")).await);
    ok(outbox.cancel(&other.message_id).await);
    assert!(ok(outbox.claim(&other.message_id).await).is_none());
    // A later entry cannot jump its thread's queue.
    let behind = ok(outbox.enqueue(message("t", "three")).await);
    assert!(ok(outbox.claim(&behind.message_id).await).is_none());
}

#[tokio::test]
async fn a_running_turn_gets_the_queue_or_the_steer_the_user_chose() {
    let outbox = open(std::path::Path::new(crate::db::IN_MEMORY), scope("a", "e")).await;
    let server = FakeServer::default();
    let turn = TurnState {
        working: true,
        active_run_id: Some("run-1".to_owned()),
    };
    for intent in [SendIntent::Auto, SendIntent::Queue, SendIntent::Steer] {
        let entry = ok(outbox
            .enqueue(NewMessage {
                intent,
                ..message("t", "while working")
            })
            .await);
        let command = ok(command_for(&entry, &[], &turn));
        let json = conn_contract::to_json(&command);
        match intent {
            SendIntent::Steer => {
                assert_eq!(json["dispatchMode"]["type"], "steer_active");
                assert_eq!(json["dispatchMode"]["targetRunId"], "run-1");
            }
            _ => assert_eq!(json["dispatchMode"]["type"], "queue_after_active"),
        }
        ok(deliver(&outbox, &entry.message_id, &turn, &server, TIMEOUT).await);
    }
    let idle = ok(outbox.enqueue(message("t", "idle")).await);
    let json = conn_contract::to_json(&ok(command_for(&idle, &[], &TurnState::default())));
    assert_eq!(json["dispatchMode"]["type"], "start_immediately");
    assert_eq!(server.committed().len(), 3);
}

#[tokio::test]
async fn a_failed_local_write_reports_an_error_and_saves_nothing() {
    let dir = ok(tempfile::tempdir());
    let path = dir.path().join("local.sqlite3");
    let outbox = open(&path, scope("a", "e")).await;
    sqlx::query("CREATE TRIGGER outbox_full BEFORE INSERT ON outbox BEGIN SELECT RAISE(ABORT, 'disk full'); END")
        .execute(&outbox.pool)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let err = outbox.enqueue(message("t", "draft")).await;
    assert!(err.is_err());
    sqlx::query("DROP TRIGGER outbox_full")
        .execute(&outbox.pool)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(ok(outbox.list().await).is_empty());
}

#[tokio::test]
async fn an_accepted_entry_shows_until_its_row_arrives_or_a_full_history_lacks_it() {
    let outbox = open(std::path::Path::new(crate::db::IN_MEMORY), scope("a", "e")).await;
    let server = FakeServer::default();
    let a = ok(outbox.enqueue(message("t", "a")).await);
    let b = ok(outbox.enqueue(message("t", "b")).await);
    drain(&outbox, &server).await;
    assert_eq!(ok(outbox.list().await).len(), 2);
    assert!(ok(outbox.ready(i64::MAX, |_| true).await).is_empty());
    assert_eq!(
        ok(outbox
            .drop_accepted_missing("t", [b.message_id.as_str()])
            .await),
        1
    );
    let left = ok(outbox.list().await);
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].message_id, b.message_id);
    let _ = a;
}

#[tokio::test]
async fn retries_back_off_up_to_a_minute() {
    assert_eq!(retry_delay_ms(1), 1_000);
    assert_eq!(retry_delay_ms(2), 2_000);
    assert_eq!(retry_delay_ms(7), 60_000);
    assert_eq!(retry_delay_ms(400), 60_000);
}

#[test]
fn ids_are_unique_within_a_process() {
    let ids: std::collections::HashSet<_> = (0..1000).map(|_| new_id("cmd")).collect();
    assert_eq!(ids.len(), 1000);
}

/// A version 3 device database with stored threads opens as version 4 with every row intact.
#[tokio::test]
async fn a_populated_version_3_cache_upgrades_in_place() {
    let dir = ok(tempfile::tempdir());
    let path = dir.path().join("local.sqlite3");
    {
        let pool = ok(sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(&path)
                    .create_if_missing(true),
            )
            .await);
        use sqlx::Executor as _;
        ok(pool.execute(crate::db::SCHEMA_V3_FOR_TEST).await);
        ok(pool
            .execute(
                "INSERT INTO threads (env, thread, cursor, record) VALUES ('env', 't', 7, '{\"id\":\"t\"}');
                 INSERT INTO rows (env, thread, kind, id, ord, body) VALUES ('env', 't', 'turnItems', 'i1', 1.0, '{\"x\":1}');
                 INSERT INTO shells (env, body) VALUES ('env', x'00');
                 INSERT INTO attachment_images (environment, thread, version, bytes) VALUES ('env', 't', 'v', x'01');
                 PRAGMA user_version = 3;",
            )
            .await);
        pool.close().await;
    }
    let outbox = open(&path, scope("a", "env")).await;
    let version: i64 = ok(sqlx::query_scalar("PRAGMA user_version")
        .fetch_one(&outbox.pool)
        .await);
    assert_eq!(version, 7);
    let rows_sql: String = ok(sqlx::query_scalar(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'rows'",
    )
    .fetch_one(&outbox.pool)
    .await);
    assert!(
        !rows_sql.to_ascii_uppercase().contains("WITHOUT ROWID"),
        "expected v6 upgrade to convert `rows` to a standard ROWID table: {rows_sql}"
    );
    for (table, count) in [
        ("threads", 1),
        ("rows", 1),
        ("shells", 1),
        ("attachment_images", 1),
    ] {
        let n: i64 = ok(sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT COUNT(*) FROM {table}"
        )))
        .fetch_one(&outbox.pool)
        .await);
        assert_eq!(n, count, "{table}");
    }
    let cursor: i64 = ok(
        sqlx::query_scalar("SELECT cursor FROM threads WHERE thread = 't'")
            .fetch_one(&outbox.pool)
            .await,
    );
    assert_eq!(cursor, 7);
    ok(outbox.enqueue(message("t", "after upgrade")).await);
    assert_eq!(ok(outbox.list().await).len(), 1);
}

#[tokio::test]
async fn dedicated_outbox_migrates_legacy_rows_and_does_not_block_on_cache_writer() {
    let dir = ok(tempfile::tempdir());
    let cache_path = dir.path().join("threads.sqlite3");
    let dedicated_path = outbox_path(&cache_path);
    assert_eq!(dedicated_path, dir.path().join("outbox.sqlite3"));

    // Seed an unsent message in the legacy shared cache database.
    let legacy = open(&cache_path, scope("a", "env")).await;
    let seeded = ok(legacy.enqueue(message("t1", "legacy draft")).await);

    // Hold a write lock on the thread cache database while opening and writing to the dedicated
    // outbox: both migration (after lock release) and new sends must use the isolated file.
    let dedicated =
        ok(Outbox::open_dedicated(&dedicated_path, Some(&cache_path), scope("a", "env")).await);
    let migrated = ok(dedicated.list().await);
    assert_eq!(migrated.len(), 1);
    assert_eq!(migrated[0].message_id, seeded.message_id);
    assert_eq!(migrated[0].text, "legacy draft");
    // Legacy table should no longer hold the migrated entry.
    assert!(ok(legacy.list().await).is_empty());

    // Holding an exclusive write transaction on `threads.sqlite3` must never block sends.
    let cache_tx = ok(legacy.pool.begin_with("BEGIN IMMEDIATE").await);
    let sent = ok(dedicated.enqueue(message("t1", "zero contention")).await);
    assert_eq!(sent.text, "zero contention");
    ok(cache_tx.rollback().await);
}

#[tokio::test]
async fn dedicated_outbox_does_not_reimport_delivered_or_cancelled_legacy_rows_on_reopen() {
    let dir = ok(tempfile::tempdir());
    let cache_path = dir.path().join("threads.sqlite3");
    let dedicated_path = outbox_path(&cache_path);

    let legacy = open(&cache_path, scope("a", "env")).await;
    let delivered = ok(legacy.enqueue(message("t1", "already delivered")).await);
    let cancelled = ok(legacy.enqueue(message("t1", "user cancelled")).await);
    // Simulate legacy cleanup failing (or racing an exclusive lock on `threads.sqlite3`) after the
    // dedicated outbox transaction commits.
    ok(sqlx::query(
        "CREATE TRIGGER block_legacy_delete BEFORE DELETE ON outbox
         BEGIN
           SELECT RAISE(ABORT, 'cleanup blocked');
         END;",
    )
    .execute(&legacy.pool)
    .await);

    let dedicated =
        ok(Outbox::open_dedicated(&dedicated_path, Some(&cache_path), scope("a", "env")).await);
    assert_eq!(
        ok(dedicated.list().await).len(),
        2,
        "both legacy rows import despite cleanup failure"
    );
    assert_eq!(
        ok(legacy.list().await).len(),
        2,
        "legacy rows remain when cleanup is blocked"
    );

    ok(dedicated
        .reconcile("t1", [delivered.message_id.as_str()])
        .await);
    ok(dedicated.cancel(&cancelled.message_id).await);
    assert!(
        ok(dedicated.list().await).is_empty(),
        "delivered and cancelled entries are removed from the dedicated outbox"
    );
    dedicated.close().await;

    // Reopening while the stale legacy rows are still present must not reimport either row.
    let reopened =
        ok(Outbox::open_dedicated(&dedicated_path, Some(&cache_path), scope("a", "env")).await);
    assert!(
        ok(reopened.list().await).is_empty(),
        "delivered and cancelled legacy rows must not be reimported on reopen"
    );
    assert_eq!(
        ok(legacy.list().await).len(),
        2,
        "stale legacy rows stay untouched while cleanup remains blocked"
    );
    reopened.close().await;

    // Once legacy cleanup can proceed, reopening removes the stale rows without reimporting them,
    // while still importing a genuinely new legacy row.
    ok(sqlx::query("DROP TRIGGER block_legacy_delete")
        .execute(&legacy.pool)
        .await);
    let fresh = ok(legacy.enqueue(message("t1", "unseen legacy row")).await);
    let reopened_after_unblock =
        ok(Outbox::open_dedicated(&dedicated_path, Some(&cache_path), scope("a", "env")).await);
    let entries = ok(reopened_after_unblock.list().await);
    assert_eq!(
        entries.len(),
        1,
        "only the previously unseen legacy row should import"
    );
    assert_eq!(
        entries[0].message_id, fresh.message_id,
        "new legacy row matches"
    );
    assert!(
        ok(legacy.list().await).is_empty(),
        "legacy outbox is drained once cleanup succeeds"
    );
    reopened_after_unblock.close().await;
    legacy.close().await;
}
