//! Replays a burst of thread events against a long open thread and counts what the pump does:
//! events in, snapshots projected, snapshots published, bytes lowered across the FFI, and how long
//! an `OpenThread` waits while the burst drains. Run with
//! `cargo test -p conn-ffi pump_bench -- --ignored --nocapture`.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use conn_client::{ClientEvent, Connection, Credential, ServerConfig};
use conn_contract::{OrchestrationV2ShellStreamItem, OrchestrationV2ThreadStreamItem, from_json};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};

use super::{
    CoreListener, FfiComposerLimits, FfiConnectionStatus, FfiSavedSession, FfiShellSnapshot,
    FfiThreadAppend, FfiThreadSnapshot, History, PumpControl, PumpState, PumpStats,
    SessionIdentity, TAG_SUBSCRIBE_THREAD, run_pump,
};
use crate::types::FfiTimelineEntry;

const LONG: &str = "bench-long";
const OTHER: &str = "bench-other";
const STREAM_ITEM: &str = "turn-item:bench-stream";

#[derive(Default)]
struct Seen {
    long: u64,
    other_at: Option<Instant>,
    bytes: u64,
    last_text_len: usize,
    /// `LONG` as an app holds it: the last snapshot with every append since.
    app: Option<FfiThreadSnapshot>,
    appends: Vec<FfiThreadAppend>,
    errors: Vec<String>,
    deleted: Vec<String>,
}

#[derive(Default)]
struct Recorder(Mutex<Seen>);

impl CoreListener for Recorder {
    fn on_status(&self, _status: FfiConnectionStatus) {}
    fn on_bearer_issued(&self, _session: FfiSavedSession) {}
    fn on_shell(&self, _snapshot: FfiShellSnapshot) {}
    fn on_thread(&self, snapshot: FfiThreadSnapshot) {
        let mut buf = Vec::new();
        let id = snapshot.thread_id.clone();
        let text_len = snapshot.entries.iter().rev().find_map(|entry| match entry {
            FfiTimelineEntry::Assistant { id, markdown, .. } if id == STREAM_ITEM => {
                Some(markdown.len())
            }
            _ => None,
        });
        let app = (id == LONG).then(|| snapshot.clone());
        <FfiThreadSnapshot as uniffi::Lower<crate::UniFfiTag>>::write(snapshot, &mut buf);
        let mut seen = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        seen.bytes += buf.len() as u64;
        if id == LONG {
            seen.long += 1;
            seen.app = app;
            if let Some(len) = text_len {
                seen.last_text_len = len;
            }
        } else if id == OTHER && seen.other_at.is_none() {
            seen.other_at = Some(Instant::now());
        }
    }
    fn on_thread_append(&self, append: FfiThreadAppend) {
        let mut buf = Vec::new();
        <FfiThreadAppend as uniffi::Lower<crate::UniFfiTag>>::write(append.clone(), &mut buf);
        let mut seen = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        seen.bytes += buf.len() as u64;
        if append.thread_id != LONG {
            return;
        }
        seen.long += 1;
        let app = seen.app.as_mut().expect("an append follows a snapshot");
        assert_eq!(app.revision, append.base_revision, "appends chain");
        app.revision = append.revision;
        let entry = app
            .entries
            .iter_mut()
            .rev()
            .find(|entry| entry.id() == append.entry_id)
            .expect("the entry is in the snapshot");
        let len = match entry {
            FfiTimelineEntry::Assistant {
                markdown,
                created_at,
                ..
            } => {
                assert_eq!(markdown.len() as u64, append.base_length);
                markdown.push_str(&append.text);
                created_at.clone_from(&append.created_at);
                markdown.len()
            }
            FfiTimelineEntry::Thinking { text, .. } => {
                assert_eq!(text.len() as u64, append.base_length);
                text.push_str(&append.text);
                text.len()
            }
            other => panic!("only text grows: {other:?}"),
        };
        if append.entry_id == STREAM_ITEM {
            seen.last_text_len = len;
        }
        seen.appends.push(append);
    }
    fn on_error(&self, message: String) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .errors
            .push(message);
    }
    fn on_providers_changed(&self) {}
    fn on_thread_deleted(&self, thread_id: String) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .deleted
            .push(thread_id);
    }
}

fn thread_shell(id: &str, minute: u32) -> Value {
    json!({
        "createdBy": "user",
        "creationSource": "web",
        "id": id,
        "projectId": "p1",
        "title": format!("Thread {id}"),
        "providerInstanceId": "claudeAgent",
        "modelSelection": { "instanceId": "claudeAgent", "model": "claude-haiku-5-5" },
        "runtimeMode": "full-access",
        "interactionMode": "default",
        "branch": "main",
        "worktreePath": null,
        "lineage": { "rootThreadId": id, "parentThreadId": null, "relationshipToParent": null },
        "forkedFrom": null,
        "activeProviderThreadId": null,
        "latestRunId": null,
        "activeRunId": null,
        "status": "running",
        "pendingRuntimeRequest": null,
        "latestVisibleMessage": null,
        "latestUserMessageAt": null,
        "hasActionableProposedPlan": false,
        "itemCount": 0,
        "visibleItemCount": 0,
        "createdAt": "2026-11-13T09:00:00.000Z",
        "updatedAt": format!("2026-11-13T09:{:02}:{:02}.000Z", minute / 60 % 60, minute % 60),
        "archivedAt": null,
        "settledOverride": null,
        "settledAt": null,
        "deletedAt": null
    })
}

fn shell(item: Value) -> ClientEvent {
    ClientEvent::Shell(from_json::<OrchestrationV2ShellStreamItem>(item).expect("shell item"))
}

fn thread(id: &str, item: Value) -> ClientEvent {
    ClientEvent::Thread {
        thread_id: id.to_owned(),
        item: from_json::<OrchestrationV2ThreadStreamItem>(item).expect("thread item"),
        generation: None,
    }
}

/// The synthetic snapshot with its one run marked running under `id`.
fn snapshot(id: &str, turns: usize) -> (Value, String, i64) {
    let raw =
        conn_state_testkit::synthetic_thread_snapshot_json(conn_state_testkit::SyntheticThread {
            turns,
            commands_per_turn: 3,
            command_output_bytes: 512,
            assistant_bytes: 1200,
        });
    let mut value: Value = serde_json::from_str(&raw).expect("snapshot json");
    value["projection"]["thread"]["id"] = json!(id);
    let run = value["projection"]["runs"][0]["id"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    value["projection"]["runs"][0]["status"] = json!("running");
    value["projection"]["runs"][0]["completedAt"] = Value::Null;
    let sequence = value["snapshotSequence"].as_i64().unwrap_or(0);
    (value, run, sequence)
}

/// One streamed assistant delta: the same item, its text `len` bytes long.
fn delta(run: &str, sequence: i64, len: usize) -> Value {
    let text: String = "lorem ipsum dolor sit amet "
        .chars()
        .cycle()
        .take(len)
        .collect();
    json!({
        "kind": "event",
        "sequence": sequence,
        "event": {
            "id": format!("event:bench:{sequence}"),
            "occurredAt": "2026-11-13T13:37:17.953Z",
            "runId": run,
            "threadId": LONG,
            "type": "turn-item.updated",
            "payload": {
                "completedAt": null,
                "id": STREAM_ITEM,
                "messageId": "message:bench-stream",
                "nativeItemRef": null,
                "nodeId": null,
                "ordinal": 9_000_000,
                "parentItemId": null,
                "providerThreadId": null,
                "providerTurnId": null,
                "runId": run,
                "startedAt": "2026-11-13T13:37:17.951Z",
                "status": "running",
                "streaming": true,
                "text": text,
                "threadId": LONG,
                "title": null,
                "type": "assistant_message",
                "updatedAt": "2026-11-13T13:37:17.952Z"
            }
        }
    })
}

#[derive(Debug)]
struct Report {
    events: u64,
    projections: u64,
    appended: u64,
    skipped_equal: u64,
    publications: u64,
    bytes: u64,
    drain_ms: f64,
    open_latency_ms: Option<f64>,
}

/// `pace` is the gap between events; `None` floods the channel at once. Every `shell_every`th
/// event is a shell row change for the open thread that leaves its header as it was; the others
/// are streamed text.
fn run_burst(turns: usize, burst: usize, pace: Option<Duration>, shell_every: usize) -> Report {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    let config = ServerConfig {
        http_base_url: "http://127.0.0.1:9/".parse().expect("url"),
        credential: Credential::Bearer("bench".into()),
    };
    // A dead server: the pump gets its events from this test, not the socket.
    let (connection, _ignored) = Connection::start(config, rt.handle());
    let dir = tempfile::tempdir().expect("dir");
    let engine = open_engine(&rt, dir.path(), &connection);
    let reader = crate::OfflineReader::new(engine.images(), connection.clone());
    let (events_tx, events_rx) = mpsc::channel::<ClientEvent>(burst + 64);
    let (ctrl_tx, ctrl_rx) = mpsc::unbounded_channel();
    let _ = ctrl_tx.send(PumpControl::EnableEngine {
        engine: Box::new(engine),
        reader,
        follow_inventory: true,
    });
    let recorder = std::sync::Arc::new(Recorder::default());
    let listener: std::sync::Arc<dyn CoreListener> = recorder.clone();
    let (shell_tx, _shell_rx) = watch::channel(None);
    let (roll_up_tx, _roll_up_rx) = watch::channel(None);
    let (status_tx, _status_rx) = watch::channel(FfiConnectionStatus::Connecting);
    let (limits_tx, _limits_rx) = watch::channel(FfiComposerLimits::default());
    rt.spawn(run_pump(
        connection,
        events_rx,
        (ctrl_rx, ctrl_tx.clone()),
        listener,
        std::sync::Arc::default(),
        (shell_tx, roll_up_tx, status_tx, limits_tx),
        SessionIdentity {
            server_url: "http://127.0.0.1:9/".into(),
            orbit_server_id: None,
            reused_session: None,
        },
    ));

    let (long, run, long_seq) = snapshot(LONG, turns);
    let (other, _, _) = snapshot(OTHER, 4);
    let _ = ctrl_tx.send(PumpControl::OpenThread(LONG.into()));
    let setup = vec![
        shell(json!({"kind": "snapshot", "snapshot": {
            "schemaVersion": 1, "snapshotSequence": 1, "projects": [],
            "threads": [thread_shell(LONG, 0), thread_shell(OTHER, 0)], "archivedThreads": []
        }})),
        shell(json!({"kind": "synchronized"})),
        thread(LONG, long),
        thread(LONG, json!({"kind": "synchronized"})),
        thread(OTHER, other),
        thread(OTHER, json!({"kind": "synchronized"})),
    ];
    rt.block_on(async {
        for event in setup {
            let _ = events_tx.send(event).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    });
    let before = stats(&rt, &ctrl_tx);
    let published_before = recorder
        .0
        .lock()
        .map(|s| (s.long, s.bytes))
        .unwrap_or_default();

    let started = Instant::now();
    let final_len = 40 + burst * 12;
    let mut open_sent = None;
    rt.block_on(async {
        for i in 0..burst {
            let sequence = long_seq + 1 + i as i64;
            let event = if i % shell_every == shell_every - 1 {
                // A shell row change for the open thread: header metadata does not change.
                shell(json!({"kind": "thread.updated", "sequence": 2 + i as i64,
                    "location": "active", "thread": thread_shell(LONG, i as u32)}))
            } else {
                thread(LONG, delta(&run, sequence, 40 + (i + 1) * 12))
            };
            let _ = events_tx.send(event).await;
            if i == burst / 4 {
                open_sent = Some(Instant::now());
                let _ = ctrl_tx.send(PumpControl::OpenThread(OTHER.into()));
            }
            if let Some(pace) = pace {
                tokio::time::sleep(pace).await;
            }
        }
        // The last event is a shell row; send one more delta so the final text is known.
        let _ = events_tx
            .send(thread(
                LONG,
                delta(&run, long_seq + 1 + burst as i64, final_len),
            ))
            .await;
        loop {
            let done = recorder
                .0
                .lock()
                .map(|s| s.last_text_len >= final_len)
                .unwrap_or(false);
            if done {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    });
    let drain_ms = started.elapsed().as_secs_f64() * 1000.0;
    let after = stats(&rt, &ctrl_tx);
    let seen = recorder
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let report = Report {
        events: after.events - before.events,
        projections: after.projections - before.projections,
        appended: after.appended - before.appended,
        skipped_equal: after.skipped_equal - before.skipped_equal,
        publications: seen.long - published_before.0,
        bytes: seen.bytes - published_before.1,
        drain_ms,
        open_latency_ms: seen
            .other_at
            .zip(open_sent)
            .map(|(at, sent)| at.saturating_duration_since(sent).as_secs_f64() * 1000.0),
    };
    drop(seen);
    let _ = ctrl_tx.send(PumpControl::Shutdown);
    rt.shutdown_timeout(Duration::from_millis(500));
    report
}

fn stats(rt: &tokio::runtime::Runtime, ctrl: &mpsc::UnboundedSender<PumpControl>) -> PumpStats {
    let (tx, rx) = oneshot::channel();
    let _ = ctrl.send(PumpControl::Stats(tx));
    rt.block_on(rx).unwrap_or_default()
}

#[test]
#[ignore = "benchmark: run with --ignored --nocapture"]
fn pump_bench() {
    for (label, pace, burst, shell_every) in [
        ("flood", None, 2000, 10),
        ("paced 2ms", Some(Duration::from_millis(2)), 2000, 10),
        (
            "shell-only paced 2ms",
            Some(Duration::from_millis(2)),
            500,
            1,
        ),
    ] {
        let report = run_burst(300, burst, pace, shell_every);
        println!(
            "pump_bench {label}: events={} projections={} appended={} skipped_equal={} publications={} ffi_bytes={} ({:.1} MB) drain_ms={:.0} open_latency_ms={}",
            report.events,
            report.projections,
            report.appended,
            report.skipped_equal,
            report.publications,
            report.bytes,
            report.bytes as f64 / 1_048_576.0,
            report.drain_ms,
            report
                .open_latency_ms
                .map_or_else(|| "n/a".to_owned(), |ms| format!("{ms:.1}")),
        );
    }
}

fn open_engine(
    rt: &tokio::runtime::Runtime,
    dir: &std::path::Path,
    connection: &Connection,
) -> conn_cache::Engine {
    rt.block_on(conn_cache::Engine::open(
        &dir.join("local.sqlite3"),
        "env",
        connection.clone(),
        conn_cache::Settings::default(),
    ))
    .expect("engine")
}

type Ctrl = mpsc::UnboundedReceiver<PumpControl>;

/// A pump fed by hand, on a dead connection, its engine on the device database in `dir`. Its
/// device reads come back on the returned receiver; the caller keeps `rt` entered.
fn bare_pump(
    rt: &tokio::runtime::Runtime,
    dir: &std::path::Path,
) -> (PumpState, std::sync::Arc<Recorder>, Ctrl) {
    bare_pump_at(rt, dir, "http://127.0.0.1:9/")
}

/// [`bare_pump`] on the server at `url`, for its history pages.
fn bare_pump_at(
    rt: &tokio::runtime::Runtime,
    dir: &std::path::Path,
    url: &str,
) -> (PumpState, std::sync::Arc<Recorder>, Ctrl) {
    let config = ServerConfig {
        http_base_url: url.parse().expect("url"),
        credential: Credential::Bearer("test".into()),
    };
    let (connection, _ignored) = Connection::start(config, rt.handle());
    let engine = open_engine(rt, dir, &connection);
    let recorder = std::sync::Arc::new(Recorder::default());
    let (ctrl_tx, ctrl_rx) = mpsc::unbounded_channel();
    let mut state = PumpState::new(
        connection.clone(),
        ctrl_tx,
        recorder.clone(),
        std::sync::Arc::default(),
        (
            watch::channel(None).0,
            watch::channel(None).0,
            watch::channel(FfiConnectionStatus::Connecting).0,
            watch::channel(FfiComposerLimits::default()).0,
        ),
        SessionIdentity {
            server_url: "http://127.0.0.1:9/".into(),
            orbit_server_id: None,
            reused_session: None,
        },
    );
    state.reader = Some(crate::OfflineReader::new(engine.images(), connection));
    state.engine = Some(engine);
    (state, recorder, ctrl_rx)
}

/// Opens `id` and hands the pump its device read.
fn open(rt: &tokio::runtime::Runtime, state: &mut PumpState, ctrl: &mut Ctrl, id: &str) {
    let _ = state.handle_control(PumpControl::OpenThread(id.into()));
    let read = rt.block_on(ctrl.recv()).expect("device read");
    assert!(matches!(read, PumpControl::FinishOpen { .. }));
    let _ = state.handle_control(read);
}

/// Opens `LONG` with a short synchronized timeline and publishes it once at `at`.
fn open_long(
    rt: &tokio::runtime::Runtime,
    state: &mut PumpState,
    ctrl: &mut Ctrl,
    at: Instant,
) -> (Value, String, i64) {
    let (long, run, sequence) = snapshot(LONG, 3);
    state.handle_event(shell(json!({"kind": "snapshot", "snapshot": {
        "schemaVersion": 1, "snapshotSequence": 1, "projects": [],
        "threads": [thread_shell(LONG, 0)], "archivedThreads": []
    }})));
    state.handle_event(shell(json!({"kind": "synchronized"})));
    open(rt, state, ctrl, LONG);
    state.handle_event(thread(LONG, long.clone()));
    state.handle_event(thread(LONG, json!({"kind": "synchronized"})));
    state.flush_due_at(at);
    (long, run, sequence)
}

fn stream_text_len(snapshot: &FfiThreadSnapshot) -> Option<usize> {
    snapshot.entries.iter().find_map(|entry| match entry {
        FfiTimelineEntry::Assistant { id, markdown, .. } if id == STREAM_ITEM => {
            Some(markdown.len())
        }
        _ => None,
    })
}

/// A kept thread's changes reach the device while it is closed, with nothing in memory. Opening
/// it draws from the device although the server never answers (the connection is dead), and so
/// does a restart on the same database.
#[test]
fn a_kept_thread_opens_from_the_device_before_the_server_answers() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let _rt = rt.enter();
    let dir = tempfile::tempdir().expect("dir");
    let (mut state, _, mut ctrl) = bare_pump(&rt, dir.path());
    let (long, run, sequence) = snapshot(LONG, 3);
    state.handle_event(thread(LONG, long));
    state.handle_event(thread(LONG, json!({"kind": "synchronized"})));
    state.handle_event(thread(LONG, delta(&run, sequence + 1, 64)));
    assert!(
        state.thread(LONG).is_none(),
        "a closed kept thread holds nothing in memory"
    );

    let open_from_device = |state: &mut PumpState, ctrl: &mut Ctrl| {
        open(&rt, state, ctrl, LONG);
        state.flush_due_at(Instant::now() + Duration::from_secs(1));
        state.published.get(LONG).cloned().expect("published")
    };
    let first = open_from_device(&mut state, &mut ctrl);
    assert!(
        !first.synchronized,
        "the device copy draws at once but is not caught up until the stream says so"
    );
    assert_eq!(stream_text_len(&first), Some(64), "with the latest change");
    drop(state);

    let (mut restarted, _, mut ctrl) = bare_pump(&rt, dir.path());
    let again = open_from_device(&mut restarted, &mut ctrl);
    assert_eq!(
        again.entries, first.entries,
        "a restart opens the same rows"
    );
    assert!(!again.synchronized);

    restarted.handle_event(thread(LONG, json!({"kind": "synchronized"})));
    restarted.flush_due_at(Instant::now() + Duration::from_secs(2));
    let current = restarted.published.get(LONG).expect("published");
    assert!(current.synchronized, "caught up once the stream says so");
    assert_eq!(current.entries, first.entries);
}

/// The thread list saved on one launch is published on the next as soon as the device database
/// opens, before the server's shell, and the server's replaces it.
#[test]
fn a_saved_thread_list_is_published_before_the_server_shell() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let _rt = rt.enter();
    let dir = tempfile::tempdir().expect("dir");
    let shell_snapshot = |sequence: i64, minute: u32| {
        shell(json!({"kind": "snapshot", "snapshot": {
            "schemaVersion": 1, "snapshotSequence": sequence, "projects": [],
            "threads": [thread_shell(LONG, minute)], "archivedThreads": []
        }}))
    };
    let (mut first, _, mut ctrl) = bare_pump(&rt, dir.path());
    first.handle_event(shell_snapshot(1, 0));
    first.handle_event(shell(json!({"kind": "synchronized"})));
    // A device read is answered after the save before it.
    open(&rt, &mut first, &mut ctrl, OTHER);
    drop(first);

    let (mut second, _, _ctrl) = bare_pump(&rt, dir.path());
    let engine = second.engine.take().expect("engine");
    let reader = second.reader.take().expect("reader");
    let _ = second.handle_control(PumpControl::EnableEngine {
        engine: Box::new(engine),
        reader,
        follow_inventory: true,
    });
    let saved = second
        .shell_watch
        .borrow()
        .clone()
        .expect("saved list published");
    assert!(!saved.synchronized, "drawn, not current");
    assert_eq!(saved.threads.len(), 1);

    second.handle_event(ClientEvent::Status(
        conn_client::ConnectionStatus::Connected,
    ));
    assert!(
        second.shell_watch.borrow().is_some(),
        "a status change keeps the saved list until the server's arrives"
    );
    second.handle_event(shell_snapshot(2, 1));
    second.handle_event(shell(json!({"kind": "synchronized"})));
    second.flush_due_at(Instant::now() + Duration::from_secs(1));
    let current = second.shell_watch.borrow().clone().expect("server shell");
    assert!(current.synchronized, "the server's shell replaces it");
}

/// The threads left last stay in memory: switching back publishes without a device read.
#[test]
fn switching_back_to_a_recent_thread_publishes_at_once() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let _rt = rt.enter();
    let dir = tempfile::tempdir().expect("dir");
    let (mut state, recorder, mut ctrl) = bare_pump(&rt, dir.path());
    let t0 = Instant::now();
    open_long(&rt, &mut state, &mut ctrl, t0);
    let _ = state.handle_control(PumpControl::CloseThread(LONG.into()));
    open(&rt, &mut state, &mut ctrl, OTHER);
    let _ = state.handle_control(PumpControl::CloseThread(OTHER.into()));
    let published = |r: &Recorder| r.0.lock().map(|s| s.long).unwrap_or_default();
    let before = published(&recorder);

    let _ = state.handle_control(PumpControl::OpenThread(LONG.into()));
    assert!(ctrl.try_recv().is_err(), "no device read: it is in memory");
    state.flush_due_at(t0 + Duration::from_secs(5));
    assert_eq!(published(&recorder), before + 1, "published at once");
}

#[test]
fn a_burst_builds_one_snapshot_per_publication_and_shell_only_changes_publish_nothing() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let _rt = rt.enter();
    let dir = tempfile::tempdir().expect("dir");
    let (mut state, recorder, mut ctrl) = bare_pump(&rt, dir.path());
    let t0 = Instant::now();
    let (_, run, sequence) = open_long(&rt, &mut state, &mut ctrl, t0);
    let published = |r: &Recorder| r.0.lock().map(|s| s.long).unwrap_or_default();
    assert_eq!(published(&recorder), 1);
    let base = state.stats;

    for minute in 1..=10 {
        state.handle_event(shell(
            json!({"kind": "thread.updated", "sequence": 1 + minute,
            "location": "active", "thread": thread_shell(LONG, minute as u32)}),
        ));
    }
    state.flush_due_at(t0 + Duration::from_secs(1));
    // The header and the open thread's shared state read the same: nothing is even built.
    assert_eq!(
        state.stats.projections - base.projections,
        0,
        "ten row changes that leave the open thread as it was, no build"
    );
    assert_eq!(state.stats.skipped_equal - base.skipped_equal, 0);
    assert_eq!(
        published(&recorder),
        1,
        "the header did not change: nothing to publish"
    );

    for i in 0..200 {
        state.handle_event(thread(LONG, delta(&run, sequence + 1 + i, 40 + i as usize)));
    }
    state.flush_due_at(t0 + Duration::from_secs(2));
    assert_eq!(state.stats.events - base.events, 210);
    assert_eq!(
        state.stats.projections - base.projections,
        1,
        "200 deltas, one build"
    );
    assert_eq!(published(&recorder), 2);
    assert_eq!(
        recorder
            .0
            .lock()
            .map(|s| s.last_text_len)
            .unwrap_or_default(),
        40 + 199,
        "the publication carries the latest text"
    );
}

/// Bytes this thread asked the allocator for, so a test sees every copy the pump makes.
struct Counting;

thread_local! {
    static ALLOCATED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn count(bytes: usize) {
    let _ = ALLOCATED.try_with(|total| total.set(total.get() + bytes as u64));
}

// SAFETY: every call goes to `System` unchanged; counting neither allocates nor unwinds.
unsafe impl std::alloc::GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        count(layout.size());
        // SAFETY: the caller's contract is `System`'s.
        unsafe { std::alloc::System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
        // SAFETY: `ptr` came from `System` through this allocator.
        unsafe { std::alloc::System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: std::alloc::Layout, size: usize) -> *mut u8 {
        count(size);
        // SAFETY: `ptr` came from `System` through this allocator.
        unsafe { std::alloc::System.realloc(ptr, layout, size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// A `livePreview` frame for [`STREAM_ITEM`], `text` added at `offset` (a `replace` without one).
fn preview(run: &str, offset: Option<usize>, text: &str) -> ClientEvent {
    let mut frame = json!({"kind": "livePreview", "itemId": STREAM_ITEM, "runId": run,
        "itemType": "assistant_message", "epoch": 1, "ordinal": 9_000_000});
    match offset {
        Some(offset) => {
            frame["action"] = json!("append");
            frame["offset"] = json!(offset);
            frame["delta"] = json!(text);
        }
        None => {
            frame["action"] = json!("replace");
            frame["text"] = json!(text);
        }
    }
    thread(LONG, frame)
}

/// The durable row of [`STREAM_ITEM`] with exactly `text`.
fn durable(run: &str, sequence: i64, text: &str, streaming: bool) -> ClientEvent {
    let mut item = delta(run, sequence, 0);
    let payload = &mut item["event"]["payload"];
    payload["text"] = json!(text);
    payload["streaming"] = json!(streaming);
    payload["status"] = json!(if streaming { "running" } else { "completed" });
    // The server stamps every write.
    payload["updatedAt"] = json!(format!(
        "2026-11-13T13:{:02}:{:02}.000Z",
        sequence / 60 % 60,
        sequence % 60
    ));
    thread(LONG, item)
}

/// Opens `LONG` with its newest rows only, so that `entries` are shown once a reply streams.
fn open_window(
    rt: &tokio::runtime::Runtime,
    state: &mut PumpState,
    ctrl: &mut Ctrl,
    entries: usize,
    at: Instant,
) -> (Value, String, i64) {
    let (mut long, run, sequence) = snapshot(LONG, 100);
    let rows = long["projection"]["visibleTurnItems"]
        .as_array_mut()
        .expect("rows");
    rows.drain(..rows.len() - (entries - 1));
    open(rt, state, ctrl, LONG);
    state.handle_event(thread(LONG, long.clone()));
    state.handle_event(thread(LONG, json!({"kind": "synchronized"})));
    state.flush_due_at(at);
    (long, run, sequence)
}

/// The app's thread, checked against a snapshot built from the pump's own state now.
fn assert_app_is_authoritative(state: &PumpState, recorder: &Recorder, when: &str) {
    let seen = recorder.0.lock().expect("recorder");
    let app = seen.app.as_ref().expect("published");
    let meta = state.resolve_thread_meta(LONG);
    let mut now = crate::types::build_thread_snapshot(
        state.thread(LONG).expect("in memory"),
        meta.as_ref(),
        state.server_config.catalog(),
    );
    now.server_clock_offset_ms = app.server_clock_offset_ms;
    now.revision = app.revision;
    assert_eq!(app, &now, "{when}");
}

/// The assistant message of [`STREAM_ITEM`], which providers send just before its turn item.
fn message(run: &str, sequence: i64, text: &str) -> ClientEvent {
    thread(
        LONG,
        json!({"kind": "event", "sequence": sequence, "event": {
            "id": format!("event:bench-message:{sequence}"), "type": "message.updated",
            "threadId": LONG, "runId": run, "occurredAt": "2026-11-13T13:37:17.953Z",
            "payload": {
                "createdBy": "agent", "creationSource": "provider", "id": "message:bench-stream",
                "threadId": LONG, "runId": run, "nodeId": null, "role": "assistant", "text": text,
                "attachments": [], "streaming": true, "createdAt": "2026-11-13T13:37:17.951Z",
                "updatedAt": "2026-11-13T13:37:17.952Z"
            }
        }}),
    )
}

/// The user's follow-up waiting behind the running turn: its message with `text`, and its run
/// with `status`.
fn follow_up(long: &Value, sequence: i64, text: &str, status: &str) -> [ClientEvent; 2] {
    let event = |sequence: i64, kind: &str, payload: Value| {
        thread(
            LONG,
            json!({"kind": "event", "sequence": sequence, "event": {
                "id": format!("event:follow-up:{sequence}"), "type": kind, "threadId": LONG,
                "occurredAt": "2026-11-13T13:37:17.953Z", "payload": payload
            }}),
        )
    };
    let mut run = long["projection"]["runs"][0].clone();
    run["id"] = json!("run:follow-up");
    run["threadId"] = json!(LONG);
    run["status"] = json!(status);
    run["userMessageId"] = json!("message:follow-up");
    run["ordinal"] = json!(run["ordinal"].as_i64().unwrap_or(0) + 1);
    run["queuePosition"] = json!(1);
    run["completedAt"] = Value::Null;
    [
        event(
            sequence,
            "message.updated",
            json!({
                "createdBy": "user", "creationSource": "web", "id": "message:follow-up",
                "threadId": LONG, "runId": "run:follow-up", "nodeId": null, "role": "user",
                "text": text, "attachments": [], "streaming": false,
                "createdAt": "2026-11-13T13:37:17.951Z", "updatedAt": "2026-11-13T13:37:17.952Z"
            }),
        ),
        event(sequence + 1, "run.updated", run),
    ]
}

/// The follow-up's rows as the app shows them.
fn follow_ups(recorder: &Recorder) -> Vec<String> {
    let seen = recorder.0.lock().expect("recorder");
    let app = seen.app.as_ref().expect("published");
    app.entries
        .iter()
        .filter_map(|entry| match entry {
            FfiTimelineEntry::QueuedUser { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

/// How a reply's text reaches the phone.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Text {
    /// `livePreview` appends.
    Previews,
    /// The turn item with its whole text.
    Items,
    /// A paragraph as Claude and ACP commit it: the message, then its turn item.
    Paragraphs,
    /// What a phone in the foreground gets: a preview each time, and every fifth a paragraph.
    Both,
}

/// The same reply streamed under 8 and under 462 entries costs the same, from each event's
/// arrival through its publication: entries gone over anywhere, bytes the pump allocates and
/// bytes serialized for the app. So it does with a follow-up waiting in the queue.
#[test]
fn append_publication_cost_ignores_unchanged_history() {
    const APPENDS: usize = 100;
    let chunk = "zażółć 日本語 e\u{301} 👩‍👩‍👧‍👦 ";
    #[derive(Debug, PartialEq)]
    struct Cost {
        appended: u64,
        projections: u64,
        entries: u64,
        visited: u64,
        serialized: u64,
        allocated: u64,
    }
    let run_stream = |entries: usize, how: Text, queued: bool| -> Cost {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let _rt = rt.enter();
        let dir = tempfile::tempdir().expect("dir");
        let (mut state, recorder, mut ctrl) = bare_pump(&rt, dir.path());
        let t0 = Instant::now();
        let window = entries - usize::from(queued);
        let (long, run, first) = open_window(&rt, &mut state, &mut ctrl, window, t0);
        let mut sequence = first;
        let mut next = || {
            sequence += 1;
            sequence
        };
        if queued {
            for event in follow_up(&long, next(), "And then?", "queued") {
                state.handle_event(event);
            }
            next();
        }
        let mut text = chunk.to_owned();
        if matches!(how, Text::Paragraphs | Text::Both) {
            state.handle_event(message(&run, next(), &text));
        }
        if how != Text::Previews {
            state.handle_event(durable(&run, next(), &text, true));
        }
        if matches!(how, Text::Previews | Text::Both) {
            state.handle_event(preview(&run, None, &text));
        }
        state.flush_due_at(t0 + Duration::from_secs(1));
        let bytes = || recorder.0.lock().map(|s| s.bytes).unwrap_or_default();
        assert_eq!(
            state.published.get(LONG).map(|s| s.entries.len()),
            Some(entries),
            "the window under test"
        );
        let base = state.stats;
        let (serialized, allocated) = (bytes(), ALLOCATED.get());
        let visited = conn_state::visits::entries_so_far();
        for i in 0..APPENDS {
            let shown = text.len();
            text.push_str(chunk);
            if matches!(how, Text::Previews | Text::Both) {
                state.handle_event(preview(&run, Some(shown), chunk));
            }
            if how == Text::Paragraphs || (how == Text::Both && i % 5 == 0) {
                state.handle_event(message(&run, next(), &text));
            }
            if matches!(how, Text::Items | Text::Paragraphs) || (how == Text::Both && i % 5 == 0) {
                state.handle_event(durable(&run, next(), &text, true));
            }
            state.flush_due_at(t0 + Duration::from_secs(2 + i as u64));
        }
        let cost = Cost {
            appended: state.stats.appended - base.appended,
            projections: state.stats.projections - base.projections,
            entries: state.stats.entries - base.entries,
            visited: conn_state::visits::entries_so_far() - visited,
            serialized: bytes() - serialized,
            allocated: ALLOCATED.get() - allocated,
        };
        println!(
            "APPENDPROOF {how:?} queued={queued} entries={entries}: publications={} snapshots={} \
             entries_published={} entries_visited={} serialized={} ({}/publication) allocated={}",
            cost.appended,
            cost.projections,
            cost.entries,
            cost.visited,
            cost.serialized,
            cost.serialized / APPENDS as u64,
            cost.allocated,
        );
        assert_app_is_authoritative(&state, &recorder, "after the stream");
        let waiting: &[&str] = if queued { &["And then?"] } else { &[] };
        assert_eq!(follow_ups(&recorder), waiting, "the queue stays as it was");
        assert_eq!(
            state.thread(LONG).and_then(|thread| thread.sequence),
            (how != Text::Previews || queued)
                .then_some(sequence)
                .or(Some(first)),
            "every durable event moves the resume point"
        );

        // A rewrite is not an append: the whole window goes out again.
        let base = state.stats;
        let visited = conn_state::visits::entries_so_far();
        state.handle_event(message(&run, first + 500, "Rewritten"));
        state.handle_event(durable(&run, first + 501, "Rewritten", true));
        if matches!(how, Text::Previews | Text::Both) {
            state.handle_event(thread(
                LONG,
                json!({"kind": "livePreview", "action": "clear", "itemId": STREAM_ITEM, "epoch": 1}),
            ));
        }
        state.flush_due_at(t0 + Duration::from_secs(500));
        assert_eq!(
            state.stats.appended, base.appended,
            "no append for a rewrite"
        );
        assert_eq!(state.stats.projections - base.projections, 1);
        assert_eq!(state.stats.entries - base.entries, entries as u64);
        // The counter does see a walk of the window.
        assert!(conn_state::visits::entries_so_far() - visited >= entries as u64);
        assert_app_is_authoritative(&state, &recorder, "after the rewrite");
        cost
    };
    for (how, queued) in [
        (Text::Previews, false),
        (Text::Items, false),
        (Text::Paragraphs, false),
        (Text::Paragraphs, true),
        (Text::Both, false),
        (Text::Both, true),
    ] {
        let short = run_stream(8, how, queued);
        let long = run_stream(462, how, queued);
        let when = format!("{how:?} queued={queued}");
        assert_eq!(short.appended, APPENDS as u64, "{when}: one append each");
        assert_eq!(short.projections, 0, "{when}: no snapshot is built");
        assert_eq!(short.entries, APPENDS as u64, "{when}: one entry each");
        // The reply is looked up from the end a few times per event, past the queued rows.
        assert!(short.visited <= 20 * APPENDS as u64, "{when}: {short:?}");
        assert_eq!(
            Cost {
                allocated: 0,
                ..short
            },
            Cost {
                allocated: 0,
                ..long
            },
            "{when}"
        );
        // Allocation also counts map growth and the device write, never the window: moving 462
        // entries once per paragraph is several times the whole stream.
        assert!(
            long.allocated.abs_diff(short.allocated) < short.allocated / 20,
            "{when}: {} under 8 entries, {} under 462",
            short.allocated,
            long.allocated
        );
    }
}

/// Paragraphs that only grow the reply leave the queue to the events that change it, and reach
/// the device as before.
#[test]
fn streamed_paragraphs_keep_the_queue_and_the_device_copy_right() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let _rt = rt.enter();
    let dir = tempfile::tempdir().expect("dir");
    let (mut state, recorder, mut ctrl) = bare_pump(&rt, dir.path());
    let mut at = Instant::now();
    let (long, run, first) = open_window(&rt, &mut state, &mut ctrl, 8, at);
    let mut text = String::from("One.");
    let mut sequence = first + 100;
    let mut step = |state: &mut PumpState, when: &str, events: Vec<ClientEvent>| {
        text.push_str("\n\nMore.");
        for event in events {
            state.handle_event(event);
        }
        state.handle_event(message(&run, sequence, &text));
        state.handle_event(durable(&run, sequence + 1, &text, true));
        sequence += 2;
        at += Duration::from_secs(1);
        state.flush_due_at(at);
        assert_app_is_authoritative(state, &recorder, when);
        follow_ups(&recorder)
    };
    assert!(step(&mut state, "alone", vec![]).is_empty());
    assert!(step(&mut state, "alone again", vec![]).is_empty());
    let asked = follow_up(&long, first + 1, "And then?", "queued").into();
    assert_eq!(step(&mut state, "queued", asked), ["And then?"]);
    assert_eq!(step(&mut state, "still queued", vec![]), ["And then?"]);
    let edited = follow_up(&long, first + 3, "And after that?", "queued").into();
    assert_eq!(step(&mut state, "edited", edited), ["And after that?"]);
    assert_eq!(step(&mut state, "waiting", vec![]), ["And after that?"]);
    let cancelled = follow_up(&long, first + 5, "And after that?", "cancelled").into();
    assert!(step(&mut state, "taken back", cancelled).is_empty());
    assert!(step(&mut state, "after it", vec![]).is_empty());
    let shown = stream_text_len(state.published.get(LONG).expect("published"));
    let resumes_from = state.thread(LONG).and_then(|thread| thread.sequence);

    // The next launch, with no server, has the last paragraph and resumes after it.
    if let Some(engine) = &state.engine {
        rt.block_on(engine.flush());
    }
    drop(state);
    let (mut restarted, _, mut ctrl) = bare_pump(&rt, dir.path());
    open(&rt, &mut restarted, &mut ctrl, LONG);
    restarted.flush_due_at(Instant::now() + Duration::from_secs(1));
    let saved = restarted.published.get(LONG).expect("the device copy");
    assert_eq!(stream_text_len(saved), shown);
    assert_eq!(
        restarted.thread(LONG).and_then(|thread| thread.sequence),
        resumes_from
    );
}

/// Everything that is not a clean append takes the full snapshot, and the app's copy is the
/// authoritative one after each step.
#[test]
fn an_unsafe_append_takes_the_authoritative_snapshot() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let _rt = rt.enter();
    let dir = tempfile::tempdir().expect("dir");
    let (mut state, recorder, mut ctrl) = bare_pump(&rt, dir.path());
    let mut at = Instant::now();
    let (long, run, sequence) = open_window(&rt, &mut state, &mut ctrl, 8, at);
    // Handles `events`, publishes, and returns (appends, snapshots) of that publication.
    let mut step = |state: &mut PumpState, when: &str, events: Vec<ClientEvent>| {
        let base = state.stats;
        for event in events {
            state.handle_event(event);
        }
        at += Duration::from_secs(1);
        state.flush_due_at(at);
        assert_app_is_authoritative(state, &recorder, when);
        (
            state.stats.appended - base.appended,
            state.stats.projections - base.projections,
        )
    };
    let first = step(&mut state, "first text", vec![preview(&run, None, "e")]);
    assert_eq!(first, (0, 1), "the first text is a snapshot");
    // A combining mark on its own joins the letter already published.
    let mark = step(
        &mut state,
        "a mark",
        vec![preview(&run, Some(1), "\u{301}")],
    );
    assert_eq!(mark, (1, 0));
    let two = vec![
        preview(&run, Some(3), " one"),
        preview(&run, Some(7), " two"),
    ];
    assert_eq!(
        step(&mut state, "two deltas", two),
        (1, 0),
        "one append for both"
    );

    let caught_up = vec![durable(&run, sequence + 1, "e\u{301} one", true)];
    assert_eq!(step(&mut state, "a durable row", caught_up), (0, 1));
    let behind = vec![durable(&run, sequence + 2, "e\u{301} one t", true)];
    assert_eq!(
        step(&mut state, "a durable row behind the preview", behind),
        (1, 0),
        "only its time moved"
    );
    let gap = vec![preview(&run, Some(99), "lost")];
    assert_eq!(step(&mut state, "a gap", gap), (0, 1));

    let mixed = vec![
        durable(&run, sequence + 3, "e\u{301} one two three", true),
        thread(LONG, echo(&long, sequence + 4, "k9")),
    ];
    assert_eq!(step(&mut state, "text with a message", mixed), (0, 1));
    let grown = vec![durable(
        &run,
        sequence + 5,
        "e\u{301} one two three four",
        true,
    )];
    assert_eq!(step(&mut state, "text after it", grown), (1, 0));
    let done = vec![durable(&run, sequence + 6, "\u{e9} corrected", false)];
    assert_eq!(step(&mut state, "a corrected end", done), (0, 1));

    // The app missed something: it gets the thread again, though nothing changed.
    let _ = state.handle_control(PumpControl::ResyncThread(LONG.into()));
    assert_eq!(step(&mut state, "a resync", vec![]), (0, 1));
    // Reconnected: the server's snapshot, then text on top of it.
    let again = vec![
        thread(LONG, long),
        thread(LONG, json!({"kind": "synchronized"})),
    ];
    assert_eq!(step(&mut state, "a new snapshot", again), (0, 1));
    let first = vec![preview(&run, None, "back")];
    assert_eq!(step(&mut state, "text again", first), (0, 1));
    let more = vec![preview(&run, Some(4), " again")];
    assert_eq!(step(&mut state, "more text", more), (1, 0));

    // Closed and opened again: the append before it names a revision no longer current.
    let _ = state.handle_control(PumpControl::CloseThread(LONG.into()));
    state.handle_event(preview(&run, Some(10), " unseen"));
    let _ = state.handle_control(PumpControl::OpenThread(LONG.into()));
    assert_eq!(step(&mut state, "a reopen", vec![]), (0, 1));
    let revisions: Vec<u64> = recorder
        .0
        .lock()
        .map(|s| s.appends.iter().map(|a| a.revision).collect())
        .unwrap_or_default();
    assert!(revisions.is_sorted(), "revisions only go up");
}

#[test]
fn a_drain_stops_at_its_bound_so_controls_are_serviced() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let dir = tempfile::tempdir().expect("dir");
    let (mut state, _, _ctrl) = bare_pump(&rt, dir.path());
    let (tx, mut rx) = mpsc::channel(512);
    for _ in 0..200 {
        tx.try_send(shell(json!({"kind": "synchronized"})))
            .expect("queued");
    }
    let first = rx.try_recv().expect("first");
    state.drain_events(first, &mut rx);
    assert_eq!(state.stats.events, super::MAX_EVENTS_PER_DRAIN as u64);
    assert_eq!(rx.len(), 200 - super::MAX_EVENTS_PER_DRAIN);
}

/// The server's row for the reply with idempotency `key`.
fn echo(long: &Value, sequence: i64, key: &str) -> Value {
    let mut item = long["projection"]["visibleTurnItems"][0]["item"].clone();
    item["id"] = json!(format!("turn-item:message-{key}"));
    item["messageId"] = json!(format!("message-{key}"));
    item["text"] = json!("hello from the phone");
    item["ordinal"] = json!(9_500_000);
    if let Some(object) = item.as_object_mut() {
        object.remove("textOmitted");
    }
    json!({"kind": "event", "sequence": sequence, "event": {
        "type": "turn-item.updated", "id": format!("event:echo:{sequence}"),
        "threadId": LONG, "occurredAt": item["updatedAt"], "payload": item
    }})
}

fn rows_for(snapshot: &FfiThreadSnapshot, key: &str) -> usize {
    let item = format!("turn-item:message-{key}");
    snapshot
        .entries
        .iter()
        .filter(|entry| match entry {
            FfiTimelineEntry::User { id, .. } | FfiTimelineEntry::QueuedUser { id, .. } => {
                *id == item
            }
            _ => false,
        })
        .count()
}

#[test]
fn a_reply_shows_at_once_and_its_echo_leaves_exactly_one_row_before_or_after_the_ack() {
    use crate::outbox::{FfiOutboxRow, FfiOutboxState};
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let _rt = rt.enter();
    let dir = tempfile::tempdir().expect("dir");
    let (mut state, _, mut ctrl) = bare_pump(&rt, dir.path());
    let t0 = Instant::now();
    let (long, _, sequence) = open_long(&rt, &mut state, &mut ctrl, t0);
    let (echoed_tx, mut echoed_rx) = tokio::sync::mpsc::unbounded_channel();
    let row = |key: &str, state: FfiOutboxState| FfiOutboxRow {
        message_id: format!("message-{key}"),
        text: "hello from the phone".into(),
        attachments: Vec::new(),
        created_at: "2026-11-26T10:00:00.000Z".into(),
        state,
        detail: None,
        editable: state == FfiOutboxState::Waiting,
    };
    let outbox = |rows: Vec<FfiOutboxRow>| PumpControl::Outbox {
        rows: [(LONG.to_owned(), rows)].into(),
        echoed: echoed_tx.clone(),
    };
    let last = |state: &PumpState| state.published.get(LONG).cloned().expect("published");
    let shown = |snapshot: &FfiThreadSnapshot, key: &str| {
        rows_for(snapshot, key)
            + snapshot
                .outbox
                .iter()
                .filter(|row| row.message_id == format!("message-{key}"))
                .count()
    };

    // Saved offline: one row under the queue, no bubble in the feed.
    let _ = state.handle_control(outbox(vec![row("k1", FfiOutboxState::Waiting)]));
    state.flush_due_at(t0 + Duration::from_millis(1));
    assert_eq!(
        shown(&last(&state), "k1"),
        1,
        "the reply shows before the server answers"
    );
    assert_eq!(rows_for(&last(&state), "k1"), 0);
    // Sending, then the thread's row arrives before the answer: still one row, and the outbox
    // hears that the entry is done.
    let _ = state.handle_control(outbox(vec![row("k1", FfiOutboxState::Sending)]));
    state.handle_event(thread(LONG, echo(&long, sequence + 1, "k1")));
    state.flush_due_at(t0 + Duration::from_secs(1));
    assert_eq!(
        shown(&last(&state), "k1"),
        1,
        "the echo replaces the pending row"
    );
    assert!(last(&state).outbox.is_empty());
    assert_eq!(
        echoed_rx.try_recv().ok(),
        Some((LONG.to_owned(), vec!["message-k1".to_owned()]))
    );

    // Accepted first, then the echo.
    let _ = state.handle_control(outbox(vec![row("k2", FfiOutboxState::Queued)]));
    state.flush_due_at(t0 + Duration::from_secs(3));
    assert_eq!(shown(&last(&state), "k2"), 1);
    assert_eq!(last(&state).outbox[0].state, FfiOutboxState::Queued);
    state.handle_event(thread(LONG, echo(&long, sequence + 2, "k2")));
    state.flush_due_at(t0 + Duration::from_secs(4));
    assert_eq!(shown(&last(&state), "k2"), 1);

    // A refusal keeps its row, marked failed, until the user edits or discards it.
    let _ = state.handle_control(outbox(vec![row("k3", FfiOutboxState::Failed)]));
    state.flush_due_at(t0 + Duration::from_secs(5));
    assert_eq!(last(&state).outbox[0].state, FfiOutboxState::Failed);
    let _ = state.handle_control(outbox(Vec::new()));
    state.flush_due_at(t0 + Duration::from_secs(6));
    assert_eq!(
        shown(&last(&state), "k3"),
        0,
        "a discarded reply leaves no row"
    );
}

/// A thread stream the server refused stays down: it is not asked for again on every shell
/// change. One that ended cleanly is.
#[test]
fn a_refused_thread_stream_is_not_asked_for_again() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let _rt = rt.enter();
    let dir = tempfile::tempdir().expect("dir");
    let (mut state, _, _ctrl) = bare_pump(&rt, dir.path());
    let ended = |key: &str, error: Option<&str>| ClientEvent::StreamEnded {
        tag: TAG_SUBSCRIBE_THREAD.to_owned(),
        key: key.to_owned(),
        error: error.map(str::to_owned),
        generation: None,
    };
    state.handle_event(ended("refused", Some("not allowed")));
    state.handle_event(ended("ended", None));
    assert!(!state.ended_threads.contains("refused"));
    assert!(
        state.ended_threads.contains("ended"),
        "waits for its shell row"
    );
}

/// A `not found` thread stream refusal forgets the dead thread from the cache without
/// surfacing a spurious error to the listener.
#[test]
fn a_not_found_thread_stream_forgets_the_dead_thread_without_error() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let _rt = rt.enter();
    let dir = tempfile::tempdir().expect("dir");
    let (mut state, sink, _ctrl) = bare_pump(&rt, dir.path());
    let (snap, _, _) = snapshot("dead-thread", 1);
    state.handle_event(thread("dead-thread", snap));
    assert!(
        state
            .engine
            .as_ref()
            .is_some_and(|e| e.stored("dead-thread")),
        "stored before refusal"
    );
    state.handle_event(ClientEvent::StreamEnded {
        tag: TAG_SUBSCRIBE_THREAD.to_owned(),
        key: "dead-thread".to_owned(),
        error: Some(
            r#"[{"_tag":"Fail","error":{"_tag":"OrchestrationV2GetThreadProjectionError","message":"Thread dead-thread does not exist.","threadId":"dead-thread"}}]"#
                .to_owned(),
        ),
        generation: None,
    });
    assert!(
        state
            .engine
            .as_ref()
            .is_some_and(|e| !e.stored("dead-thread")),
        "dead thread forgotten"
    );
    assert!(!state.ended_threads.contains("dead-thread"));
    assert!(
        sink.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .errors
            .is_empty(),
        "no spurious error surfaced for dead thread"
    );
}

/// A synchronized shell holding `T` and a task, awaiting approval, delegated from `from`'s `T`.
fn shared_id_pump(
    rt: &tokio::runtime::Runtime,
    dir: &std::path::Path,
    from: &str,
) -> (PumpState, Ctrl) {
    let (mut state, _, ctrl) = bare_pump(rt, dir);
    let mut task = thread_shell("task", 0);
    task["delegatedFrom"] = json!({"environmentId": from, "threadId": "T", "title": "T"});
    task["pendingRuntimeRequest"] =
        json!({"id": "r", "kind": "command", "createdAt": "2026-11-13T09:00:00.000Z"});
    let mut parent = thread_shell("T", 0);
    parent["status"] = json!("idle");
    state.handle_event(shell(json!({"kind": "snapshot", "snapshot": {
        "schemaVersion": 1, "snapshotSequence": 1, "projects": [],
        "threads": [parent, task], "archivedThreads": []
    }})));
    state.handle_event(shell(json!({"kind": "synchronized"})));
    state.flush_due_at(Instant::now() + Duration::from_secs(1));
    (state, ctrl)
}

fn activity_of(state: &PumpState, id: &str) -> Option<crate::types::FfiThreadActivity> {
    let snapshot = state.shell_watch.borrow().clone()?;
    snapshot
        .threads
        .iter()
        .find(|t| t.id == id)
        .map(|t| t.activity)
}

/// The inbox's roll-up reads a dropped environment's last shell no longer: an approval answered
/// there meanwhile must not keep another machine's thread flagged.
#[test]
fn a_dropped_connection_clears_the_roll_up_shell_until_the_server_shell_returns() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let _rt = rt.enter();
    let dir = tempfile::tempdir().expect("dir");
    let (mut state, _ctrl) = shared_id_pump(&rt, dir.path(), "b");
    assert!(state.roll_up_watch.borrow().is_some(), "published");

    state.handle_event(ClientEvent::Status(
        conn_client::ConnectionStatus::Reconnecting { attempt: 1 },
    ));
    assert!(
        state.roll_up_watch.borrow().is_none(),
        "dropped: no roll-up"
    );

    state.handle_event(shell(json!({"kind": "synchronized"})));
    state.flush_due_at(Instant::now() + Duration::from_secs(2));
    assert!(state.roll_up_watch.borrow().is_some(), "current again");
}

/// A and B both hold `T`. A task on A delegated from B's `T` flags B's `T` through the inbox's
/// cross-environment roll-up, never A's own `T`.
#[test]
fn a_named_core_does_not_flag_its_thread_for_a_task_another_environment_delegated() {
    use crate::types::FfiThreadActivity::NeedsAttention;
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let _rt = rt.enter();
    let dir = tempfile::tempdir().expect("dir");
    let (mut state, _ctrl) = shared_id_pump(&rt, dir.path(), "b");
    // Unnamed, the shell matches the task to `T` by bare id.
    assert_eq!(activity_of(&state, "T"), Some(NeedsAttention));
    let _ = state.handle_control(PumpControl::NameEnvironment("a".into()));
    state.flush_due_at(Instant::now() + Duration::from_secs(2));
    assert_ne!(activity_of(&state, "T"), Some(NeedsAttention));

    // A's own `T` still rolls up the task it delegated.
    let dir = tempfile::tempdir().expect("dir");
    let (mut state, _ctrl) = shared_id_pump(&rt, dir.path(), "a");
    let _ = state.handle_control(PumpControl::NameEnvironment("a".into()));
    state.flush_due_at(Instant::now() + Duration::from_secs(2));
    assert_eq!(activity_of(&state, "T"), Some(NeedsAttention));
}

/// The thread list saved on the device keeps the core's environment name: on the next launch, A's
/// own `T` is not flagged for a task B's `T` delegated, before or after A's server shell returns.
#[test]
fn a_saved_thread_list_keeps_the_cores_environment_name() {
    use crate::types::FfiThreadActivity::NeedsAttention;
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let _rt = rt.enter();
    let dir = tempfile::tempdir().expect("dir");
    let (mut first, mut ctrl) = shared_id_pump(&rt, dir.path(), "b");
    // A device read is answered after the save before it.
    open(&rt, &mut first, &mut ctrl, OTHER);
    drop(first);

    let (mut second, _, _ctrl) = bare_pump(&rt, dir.path());
    let engine = second.engine.take().expect("engine");
    let reader = second.reader.take().expect("reader");
    // The session names the core before the device database opens (`PrepareOffline`).
    let _ = second.handle_control(PumpControl::NameEnvironment("a".into()));
    let _ = second.handle_control(PumpControl::EnableEngine {
        engine: Box::new(engine),
        reader,
        follow_inventory: true,
    });
    let saved = second
        .shell_watch
        .borrow()
        .clone()
        .expect("saved list published");
    assert!(!saved.synchronized);
    assert_ne!(activity_of(&second, "T"), Some(NeedsAttention));
}

// -- History window -----------------------------------------------------------------------------

/// The prompts a snapshot draws, by turn number (`turn-item:user-<n>`), oldest first.
fn drawn_turns(snapshot: &FfiThreadSnapshot) -> Vec<usize> {
    snapshot
        .entries
        .iter()
        .filter_map(|entry| match entry {
            FfiTimelineEntry::User { id, .. } => id.strip_prefix("turn-item:user-")?.parse().ok(),
            _ => None,
        })
        .collect()
}

/// A synthetic thread of `turns` turns, five rows each (a prompt, three commands, a reply):
/// its snapshot holds the newest `newest` turns with a history cursor, and `page(cursor)` is the
/// server's older page before turn `cursor`, at most `per_page` turns.
struct Turns {
    rows: Vec<Value>,
    messages: Vec<Value>,
    template: Value,
}

impl Turns {
    fn new(turns: usize) -> Self {
        let raw = conn_state_testkit::synthetic_thread_snapshot_json(
            conn_state_testkit::SyntheticThread {
                turns,
                commands_per_turn: 3,
                command_output_bytes: 64,
                assistant_bytes: 200,
            },
        );
        let template: Value = serde_json::from_str(&raw).expect("snapshot json");
        let mut rows = template["projection"]["visibleTurnItems"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let messages = template["projection"]["messages"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert_eq!(rows.len(), turns * 5);
        // The template comes from another thread. Model local rows with their real ordinals.
        for row in &mut rows {
            row["sourceThreadId"] = json!(LONG);
            row["item"]["threadId"] = json!(LONG);
        }
        Self {
            rows,
            messages,
            template,
        }
    }

    fn slice(&self, from: usize, to: usize) -> (Vec<Value>, Vec<Value>) {
        let rows = self.rows[from * 5..to * 5].to_vec();
        let ids: std::collections::HashSet<&str> = rows
            .iter()
            .filter_map(|row| row["item"]["messageId"].as_str())
            .collect();
        let messages = self
            .messages
            .iter()
            .filter(|m| m["id"].as_str().is_some_and(|id| ids.contains(id)))
            .cloned()
            .collect();
        (rows, messages)
    }

    /// The stream's snapshot of turns `from..to`, older history before `from`.
    fn snapshot(&self, id: &str, from: usize, to: usize) -> Value {
        let (rows, messages) = self.slice(from, to);
        let mut value = self.template.clone();
        value["projection"]["thread"]["id"] = json!(id);
        value["projection"]["visibleTurnItems"] = Value::Array(rows);
        value["projection"]["messages"] = Value::Array(messages);
        value["historyCursor"] = json!(format!("before:{from}"));
        value["hasMoreHistory"] = json!(from > 0);
        value
    }

    /// Cursor, around and exclusive-after reads use the same timeline and stable ids.
    fn page(&self, path: &str, per_page: usize) -> Option<Value> {
        let url = url::Url::parse(&format!("http://localhost{path}")).ok()?;
        let (key, value) = url.query_pairs().next()?;
        let limit = per_page * 5;
        let (from, to) = match key.as_ref() {
            "cursor" => {
                let end = value.strip_prefix("before:")?.parse::<usize>().ok()? * 5;
                (end.saturating_sub(limit), end)
            }
            "aroundItemId" | "afterItemId" => {
                let index = self
                    .rows
                    .iter()
                    .position(|row| row["item"]["id"] == value.as_ref())?;
                let start = if key == "afterItemId" {
                    index + 1
                } else {
                    (index / 5).saturating_sub(per_page / 2) * 5
                };
                (start, (start + limit).min(self.rows.len()))
            }
            _ => return None,
        };
        Some(json!({
            "snapshotSequence": self.template["snapshotSequence"],
            "items": self.rows.get(from..to)?,
            "nextCursor": (from > 0).then(|| format!("before:{}", from/5)),
            "hasMoreHistory": from > 0,
            "hasNewer": to < self.rows.len(),
        }))
    }
}

/// Serve one bounded page per history read. Count invalid anchors too.
async fn history_server(
    turns: std::sync::Arc<Turns>,
    per_page: usize,
) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listener");
    let url = format!("http://{}/", listener.local_addr().expect("addr"));
    let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let served = count.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let turns = turns.clone();
            let served = served.clone();
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut buf = [0u8; 4096];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match socket.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                let head = String::from_utf8_lossy(&head);
                let path = head.split_whitespace().nth(1).unwrap_or_default();
                if !path.contains("/history?") {
                    return;
                }
                served.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let response = if let Some(page) = turns.page(path, per_page) {
                    let body = page.to_string();
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                } else {
                    "HTTP/1.1 400 Bad Request\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                        .into()
                };
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    (url, count)
}

/// A server with a distant tail, ten turns already available offline.
const TURNS: usize = 240;
fn windowed_pump(
    rt: &tokio::runtime::Runtime,
    dir: &std::path::Path,
) -> (
    PumpState,
    Ctrl,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
) {
    let turns = std::sync::Arc::new(Turns::new(TURNS));
    let (url, served) = rt.block_on(history_server(turns.clone(), 12));
    let (mut state, _, mut ctrl) = bare_pump_at(rt, dir, &url);
    // The stream's snapshot reaches the device while the thread is closed.
    state.handle_event(thread(LONG, turns.snapshot(LONG, TURNS - 10, TURNS)));
    state.handle_event(thread(LONG, json!({"kind": "synchronized"})));
    open(rt, &mut state, &mut ctrl, LONG);
    state.flush_due_at(Instant::now() + Duration::from_secs(1));
    (state, ctrl, served)
}

fn published(state: &mut PumpState) -> FfiThreadSnapshot {
    state.flush_due_at(Instant::now() + Duration::from_secs(5));
    state.published.get(LONG).cloned().expect("published")
}

fn navigate(
    rt: &tokio::runtime::Runtime,
    state: &mut PumpState,
    ctrl: &mut Ctrl,
    request: History,
) -> FfiThreadSnapshot {
    let _ = state.handle_control(PumpControl::LoadHistory(LONG.into(), request));
    if state.history.contains_key(LONG) {
        let page = rt
            .block_on(tokio::time::timeout(Duration::from_secs(10), ctrl.recv()))
            .expect("page in time")
            .expect("page");
        assert!(matches!(page, PumpControl::FinishHistory { .. }));
        let _ = state.handle_control(page);
    }
    assert!(!state.history.contains_key(LONG), "no page chains");
    let snapshot = published(state);
    assert!(!snapshot.loading_earlier && !snapshot.loading_newer);
    snapshot
}

fn seek(turn: Option<usize>, token: &str) -> History {
    History::Seek {
        entry_id: turn.map(|n| format!("turn-item:user-{n}")),
        request_id: token.to_owned(),
    }
}

#[test]
fn sustained_paging_slides_both_edges_without_duplicate_requests() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let _rt = rt.enter();
    let dir = tempfile::tempdir().expect("dir");
    let (mut state, mut ctrl, served) = windowed_pump(&rt, dir.path());
    let mut previous = published(&mut state);
    assert!(previous.has_earlier && !previous.has_newer);
    assert_eq!(drawn_turns(&previous).last(), Some(&(TURNS - 1)));
    assert!(previous.entries.len() <= 75);
    assert_eq!(served.load(std::sync::atomic::Ordering::SeqCst), 0);
    // Phase 1: sustained upward paging loads every older page back to turn 0 while keeping all
    // already-loaded newer turns in memory (no tail eviction, no refetch when scrolling back down).
    let mut up_steps = 0;
    while previous.has_earlier {
        let before = drawn_turns(&previous);
        let edge = *before.first().expect("boundary");
        let _ = state.handle_control(PumpControl::HistoryAnchor(
            LONG.into(),
            Some(format!("turn-item:user-{edge}")),
        ));
        let calls = served.load(std::sync::atomic::Ordering::SeqCst);
        for _ in 0..5 {
            let _ = state.handle_control(PumpControl::LoadHistory(LONG.into(), History::Older));
        }
        let next = navigate(&rt, &mut state, &mut ctrl, History::Older);
        assert!(!next.history_failed);
        assert!(
            !next.has_newer,
            "scrolling upward must retain already-loaded newer turns"
        );
        let after = drawn_turns(&next);
        assert!(
            after.contains(&edge),
            "reading anchor {edge} survived {after:?}"
        );
        assert!(
            after.windows(2).all(|pair| pair[1] == pair[0] + 1),
            "continuous turns: {after:?}"
        );
        assert!(after.first() < before.first());
        assert_eq!(after.last(), Some(&(TURNS - 1)));
        assert!(served.load(std::sync::atomic::Ordering::SeqCst) <= calls + 1);
        previous = next;
        up_steps += 1;
        assert!(
            up_steps <= TURNS / 5 + 2,
            "stalled at {after:?}, newer=false"
        );
    }
    assert!(up_steps > 12);
    assert_eq!(drawn_turns(&previous).first(), Some(&0));
    assert_eq!(drawn_turns(&previous).last(), Some(&(TURNS - 1)));
    assert!(!previous.has_newer);

    // Phase 2: on a freshly opened thread (tail only in memory), a disconnected seek to turn 0
    // followed by sustained downward paging appends newer pages back to the live tail while
    // keeping older pages loaded.
    let dir2 = tempfile::tempdir().expect("dir2");
    let (mut state, mut ctrl, served) = windowed_pump(&rt, dir2.path());
    previous = navigate(&rt, &mut state, &mut ctrl, seek(Some(0), "top"));
    assert!(previous.has_newer);
    let mut down_steps = 0;
    while previous.has_newer {
        let before = drawn_turns(&previous);
        let edge = *before.last().expect("boundary");
        let _ = state.handle_control(PumpControl::HistoryAnchor(
            LONG.into(),
            Some(format!("turn-item:user-{edge}")),
        ));
        let calls = served.load(std::sync::atomic::Ordering::SeqCst);
        for _ in 0..5 {
            let _ = state.handle_control(PumpControl::LoadHistory(LONG.into(), History::Newer));
        }
        let next = navigate(&rt, &mut state, &mut ctrl, History::Newer);
        assert!(!next.history_failed);
        let after = drawn_turns(&next);
        assert!(
            after.contains(&edge),
            "reading anchor {edge} survived {after:?}"
        );
        assert!(
            after.windows(2).all(|pair| pair[1] == pair[0] + 1),
            "continuous turns: {after:?}"
        );
        assert!(next.entries.last() != previous.entries.last() && after.last() >= before.last());
        assert_eq!(
            after.first(),
            before.first(),
            "scrolling downward after seek retains loaded older turns"
        );
        assert!(served.load(std::sync::atomic::Ordering::SeqCst) <= calls + 1);
        previous = next;
        down_steps += 1;
        assert!(
            down_steps <= TURNS / 5 + 2,
            "stalled at {after:?}, newer=true"
        );
    }
    assert!(down_steps > 12);
    assert_eq!(drawn_turns(&previous).last(), Some(&(TURNS - 1)));
    assert!(!previous.has_newer);
    // The device serves the return trip from cache without re-fetching every turn from server.
    assert!(served.load(std::sync::atomic::Ordering::SeqCst) <= TURNS.div_ceil(12) + 2);
}

#[test]
fn outline_seek_and_return_after_eviction_do_not_walk_pages() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let _rt = rt.enter();
    let dir = tempfile::tempdir().expect("dir");
    let (mut state, mut ctrl, served) = windowed_pump(&rt, dir.path());
    let calls = || served.load(std::sync::atomic::Ordering::SeqCst);
    let warm = navigate(&rt, &mut state, &mut ctrl, seek(Some(TURNS - 1), "warm"));
    assert_eq!(warm.history_request_id.as_deref(), Some("warm"));
    assert_eq!(calls(), 0);
    let jumped = navigate(&rt, &mut state, &mut ctrl, seek(Some(18), "outline"));
    assert!(jumped.has_newer && jumped.has_earlier);
    assert!(drawn_turns(&jumped).contains(&18));
    assert_eq!(calls(), 1);
    let forward = navigate(&rt, &mut state, &mut ctrl, History::Newer);
    assert_eq!(calls(), 2);
    assert!(drawn_turns(&forward).contains(&24));
    assert!(forward.has_newer && !forward.history_failed);
    let _ = state.handle_control(PumpControl::CloseThread(LONG.into()));
    for index in 0..4 {
        let id = format!("other-{index}");
        open(&rt, &mut state, &mut ctrl, &id);
        let _ = state.handle_control(PumpControl::CloseThread(id));
    }
    assert!(state.thread(LONG).is_none());
    open(&rt, &mut state, &mut ctrl, LONG);
    let back = navigate(&rt, &mut state, &mut ctrl, seek(Some(18), "restore"));
    assert_eq!(back.history_request_id.as_deref(), Some("restore"));
    assert!(drawn_turns(&back).contains(&18));
    assert!(calls() <= 3);
    let latest = navigate(&rt, &mut state, &mut ctrl, seek(None, "latest"));
    assert!(!latest.has_newer);
    assert_eq!(drawn_turns(&latest).last(), Some(&(TURNS - 1)));
    let before = calls();
    let deleted = navigate(&rt, &mut state, &mut ctrl, seek(Some(999), "deleted"));
    assert!(!deleted.has_newer && !deleted.history_failed);
    assert_eq!(drawn_turns(&deleted).last(), Some(&(TURNS - 1)));
    assert_eq!(calls(), before + 1);
}

#[test]
fn old_pages_cannot_complete_a_new_selection_or_jump() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let _rt = rt.enter();
    let dir = tempfile::tempdir().expect("dir");
    let (mut state, mut ctrl, _) = windowed_pump(&rt, dir.path());
    let _ = state.handle_control(PumpControl::LoadHistory(LONG.into(), seek(Some(10), "old")));
    let late = rt.block_on(ctrl.recv()).expect("old result");
    let _ = state.handle_control(PumpControl::CloseThread(LONG.into()));
    let _ = state.handle_control(PumpControl::OpenThread(LONG.into()));
    let _ = state.handle_control(PumpControl::LoadHistory(
        LONG.into(),
        seek(Some(20), "superseded"),
    ));
    let superseded = rt.block_on(ctrl.recv()).expect("superseded result");
    let chosen = navigate(&rt, &mut state, &mut ctrl, seek(Some(100), "chosen"));
    assert!(drawn_turns(&chosen).contains(&100));
    let _ = state.handle_control(late);
    let _ = state.handle_control(superseded);
    assert_eq!(published(&mut state), chosen);
}

#[test]
fn a_new_snapshot_during_restore_reissues_only_the_target_read() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let _rt = rt.enter();
    let dir = tempfile::tempdir().expect("dir");
    let (mut state, mut ctrl, served) = windowed_pump(&rt, dir.path());
    let _ = state.handle_control(PumpControl::LoadHistory(
        LONG.into(),
        seek(Some(60), "restore"),
    ));
    let late = rt.block_on(ctrl.recv()).expect("first read");
    let turns = Turns::new(TURNS + 1);
    state.handle_event(thread(LONG, turns.snapshot(LONG, TURNS - 9, TURNS + 1)));
    let _ = state.handle_control(late);
    assert!(state.history.contains_key(LONG));
    let fresh = rt
        .block_on(tokio::time::timeout(Duration::from_secs(10), ctrl.recv()))
        .expect("restore read in time")
        .expect("fresh read");
    let _ = state.handle_control(fresh);
    let restored = published(&mut state);
    assert_eq!(restored.history_request_id.as_deref(), Some("restore"));
    assert!(drawn_turns(&restored).contains(&60));
    assert_eq!(served.load(std::sync::atomic::Ordering::SeqCst), 2);
}

#[test]
fn live_events_leave_a_history_reader_in_place_until_jump_to_latest() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let _rt = rt.enter();
    let dir = tempfile::tempdir().expect("dir");
    let (mut state, mut ctrl, served) = windowed_pump(&rt, dir.path());
    let before = navigate(&rt, &mut state, &mut ctrl, seek(Some(12), "history"));
    let turns = Turns::new(TURNS + 8);
    let sequence = turns.template["snapshotSequence"]
        .as_i64()
        .unwrap_or_default();
    for (n, row) in turns.rows[TURNS * 5..].iter().enumerate() {
        let seq = sequence + 1 + i64::try_from(n).expect("small fixture");
        state.handle_event(thread(LONG, turn_item_event(row, seq)));
    }
    let history = published(&mut state);
    assert_eq!(history.entries, before.entries);
    assert!(history.has_newer);
    let latest = navigate(&rt, &mut state, &mut ctrl, seek(None, "latest"));
    assert_eq!(drawn_turns(&latest).last(), Some(&(TURNS + 7)));
    assert!(!latest.has_newer);
    assert_eq!(served.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// Past the device's copy with no server to answer, the snapshot says the page failed, so the
/// app can say why nothing came in. Asking again keeps it up (no flicker on every scroll); a
/// reconnect clears it.
#[test]
fn an_older_page_that_cannot_be_read_says_so() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let _rt = rt.enter();
    let dir = tempfile::tempdir().expect("dir");
    let turns = Turns::new(20);
    let (mut state, _, mut ctrl) = bare_pump(&rt, dir.path());
    state.handle_event(thread(LONG, turns.snapshot(LONG, 15, 20)));
    state.handle_event(thread(LONG, json!({"kind": "synchronized"})));
    open(&rt, &mut state, &mut ctrl, LONG);
    let first = published(&mut state);
    assert_eq!(drawn_turns(&first), (15..20).collect::<Vec<_>>());
    assert!(first.has_earlier && !first.history_failed);

    let failed = navigate(&rt, &mut state, &mut ctrl, History::Older);
    assert!(failed.history_failed, "the dead server's page failed");
    assert_eq!(drawn_turns(&failed), (15..20).collect::<Vec<_>>());
    assert!(failed.has_earlier, "still worth asking again");

    // Asking again while it fails keeps the notice up the whole time.
    let _ = state.handle_control(PumpControl::LoadHistory(LONG.into(), History::Older));
    assert!(state.history.contains_key(LONG));
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        published(&mut state).history_failed,
        "no flicker while it asks"
    );
    let again = rt
        .block_on(tokio::time::timeout(Duration::from_secs(10), ctrl.recv()))
        .expect("page in time")
        .expect("page");
    let _ = state.handle_control(again);
    assert!(published(&mut state).history_failed);

    // Connected again: the page may load now.
    state.handle_event(ClientEvent::Status(
        conn_client::ConnectionStatus::Connected,
    ));
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        !published(&mut state).history_failed,
        "a reconnect clears it"
    );
}

/// One `turn-item.updated` event carrying the turn row `row`.
fn turn_item_event(row: &Value, sequence: i64) -> Value {
    let item = &row["item"];
    json!({
        "kind": "event",
        "sequence": sequence,
        "event": {
            "id": format!("event:catch-up:{sequence}"),
            "occurredAt": "2026-11-13T13:37:17.953Z",
            "runId": item["runId"],
            "threadId": LONG,
            "type": "turn-item.updated",
            "payload": item,
        }
    })
}

/// Catch-up follows a live reader without growing the projected window.
#[test]
fn a_stale_device_copy_catches_up_at_the_live_tail() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let _rt = rt.enter();
    let dir = tempfile::tempdir().expect("dir");
    let turns = Turns::new(30);
    let (mut state, _, mut ctrl) = bare_pump(&rt, dir.path());
    // The device holds turns 10..20; ten more prompts were made elsewhere since.
    let snapshot = turns.snapshot(LONG, 10, 20);
    let sequence = snapshot["snapshotSequence"].as_i64().unwrap_or(0);
    state.handle_event(thread(LONG, snapshot));
    state.handle_event(thread(LONG, json!({"kind": "synchronized"})));
    open(&rt, &mut state, &mut ctrl, LONG);
    let stale = published(&mut state);
    assert_eq!(drawn_turns(&stale).last(), Some(&19));

    // The catch-up: the ten new turns, then the stream is current.
    for (n, row) in turns.rows[20 * 5..30 * 5].iter().enumerate() {
        let seq = sequence + 1 + i64::try_from(n).unwrap_or(0);
        state.handle_event(thread(LONG, turn_item_event(row, seq)));
    }
    state.handle_event(thread(LONG, json!({"kind": "synchronized"})));
    std::thread::sleep(Duration::from_millis(100));
    let current = published(&mut state);
    assert_eq!(drawn_turns(&current).last(), Some(&29));
    assert!(!current.has_newer);
    assert!(current.has_earlier);
}

/// The stream's snapshot of `turns` turns of five rows, where turn `long` also has `extra`
/// commands: one turn longer than a device page.
fn snapshot_with_long_turn(turns: usize, long: usize, extra: usize) -> Value {
    let base = Turns::new(turns);
    let mut rows = Vec::new();
    for (index, row) in base.rows.iter().enumerate() {
        let mut row = row.clone();
        let ordinal = row["item"]["ordinal"].as_i64().unwrap_or(0) * 1000;
        row["item"]["ordinal"] = json!(ordinal);
        rows.push(row.clone());
        // After the long turn's prompt: its extra commands, between it and the next row.
        if index == long * 5 {
            let command = &base.rows[long * 5 + 1];
            for n in 0..extra {
                let mut extra_row = command.clone();
                let id = format!("turn-item:long-cmd-{n}");
                extra_row["sourceItemId"] = json!(id);
                extra_row["item"]["id"] = json!(id);
                extra_row["item"]["ordinal"] = json!(ordinal + 1 + i64::try_from(n).unwrap_or(0));
                rows.push(extra_row);
            }
        }
    }
    for (position, row) in rows.iter_mut().enumerate() {
        row["position"] = json!(position);
    }
    let mut value = base.template.clone();
    value["projection"]["thread"]["id"] = json!(LONG);
    value["projection"]["visibleTurnItems"] = Value::Array(rows);
    value["projection"]["messages"] = Value::Array(base.messages);
    value["hasMoreHistory"] = json!(false);
    value
}

/// A very long turn can contain many pages with no prompts. Each gesture reads one
/// device page and the reader can return to the tail with the server offline.
#[test]
fn offline_paging_needs_no_prompt_boundary() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let _rt = rt.enter();
    let dir = tempfile::tempdir().expect("dir");
    let (mut state, _, mut ctrl) = bare_pump(&rt, dir.path());
    state.handle_event(thread(LONG, snapshot_with_long_turn(1, 0, 1200)));
    state.handle_event(thread(LONG, json!({"kind": "synchronized"})));
    open(&rt, &mut state, &mut ctrl, LONG);
    let mut current = published(&mut state);
    assert!(current.entries.len() <= 75);
    for _ in 0..6 {
        let previous = current;
        current = navigate(&rt, &mut state, &mut ctrl, History::Older);
        assert!(current.has_earlier && !current.history_failed);
        assert_ne!(current.entries.first(), previous.entries.first());
        assert_eq!(
            current.entries.last(),
            previous.entries.last(),
            "paging upward retains already-loaded tail rows"
        );
        assert!(current.entries.len() > previous.entries.len());
    }
    assert!(!current.has_newer);
    let latest = navigate(&rt, &mut state, &mut ctrl, seek(None, "offline"));
    assert!(!latest.has_newer && !latest.history_failed);
}

#[test]
fn an_empty_final_newer_read_clears_history_without_reporting_failure() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let _rt = rt.enter();
    let dir = tempfile::tempdir().expect("dir");
    let (mut state, mut ctrl, served) = windowed_pump(&rt, dir.path());
    // The device is already at the last item when an edge is rechecked.
    state
        .engine
        .as_mut()
        .expect("engine")
        .thread_mut(LONG)
        .expect("held")
        .has_newer_history = true;
    let tail = navigate(&rt, &mut state, &mut ctrl, History::Newer);
    assert!(!tail.has_newer);
    assert!(!tail.history_failed);
    assert_eq!(drawn_turns(&tail).last(), Some(&(TURNS - 1)));
    assert_eq!(served.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[test]
fn stream_between_latest_read_and_pump_completion_rejoins_the_live_tail() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let _rt = rt.enter();
    let dir = tempfile::tempdir().expect("dir");
    let (mut state, mut ctrl, _) = windowed_pump(&rt, dir.path());
    assert!(navigate(&rt, &mut state, &mut ctrl, seek(Some(12), "history")).has_newer);
    let _ = state.handle_control(PumpControl::LoadHistory(LONG.into(), seek(None, "latest")));
    let reply = rt
        .block_on(tokio::time::timeout(Duration::from_secs(10), ctrl.recv()))
        .expect("read in time")
        .expect("reply");
    assert!(matches!(reply, PumpControl::FinishHistory { .. }));
    let turns = Turns::new(TURNS + 1);
    let seq = turns.template["snapshotSequence"]
        .as_i64()
        .expect("sequence");
    let row = &turns.rows[TURNS * 5];
    state.handle_event(thread(LONG, turn_item_event(row, seq + 1)));
    for n in 2..=250 {
        state.handle_event(thread(LONG, delta("stream", seq + n, n as usize)));
    }
    let _ = state.handle_control(reply);
    let tail = published(&mut state);
    assert!(!tail.has_newer && !tail.history_failed);
    assert_eq!(drawn_turns(&tail).last(), Some(&TURNS));
    assert_eq!(tail.history_request_id.as_deref(), Some("latest"));
    assert_eq!(stream_text_len(&tail), Some(250));
    state.handle_event(thread(LONG, delta("stream", seq + 251, 251)));
    state.flush_due_at(Instant::now() + Duration::from_secs(6));
    assert_eq!(stream_text_len(&state.published[LONG]), Some(251));
}

/// The shared open-thread fixture through the pump: each listed step's row (and a child that
/// asks, or one that no longer does) arrives as a shell-only `thread.updated`, and each
/// connection change as a status, with the open thread's timeline left as it was. Every step
/// republishes the open snapshot with the shell-decided facts the fixture expects: the goal, the
/// activity, the request and unread.
#[test]
fn shell_only_changes_republish_the_open_thread_state_from_the_shared_fixture() {
    use crate::open_thread::tests::{OPEN_THREAD_FIXTURE, child_row, open_state_json, step_row};

    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let _rt = rt.enter();
    let dir = tempfile::tempdir().expect("dir");
    let (mut state, _, mut ctrl) = bare_pump(&rt, dir.path());
    let fixture: Value = serde_json::from_str(OPEN_THREAD_FIXTURE).expect("fixture");
    let id = fixture["base"]["id"].as_str().expect("base id").to_owned();
    let (timeline, _, _) = snapshot(&id, 3);
    state.handle_event(shell(json!({"kind": "snapshot", "snapshot": {
        "schemaVersion": 1, "snapshotSequence": 1, "projects": [],
        "threads": [], "archivedThreads": []
    }})));
    state.handle_event(shell(json!({"kind": "synchronized"})));
    state.handle_event(ClientEvent::Status(
        conn_client::ConnectionStatus::Connected,
    ));
    open(&rt, &mut state, &mut ctrl, &id);
    state.handle_event(thread(&id, timeline));
    state.handle_event(thread(&id, json!({"kind": "synchronized"})));
    let mut at = Instant::now() + Duration::from_secs(1);
    state.flush_due_at(at);
    let entries = state.published.get(&id).expect("published").entries.clone();

    let mut connected = true;
    let mut sequence = 2;
    let mut replayed = 0;
    for step in fixture["steps"].as_array().expect("steps") {
        let name = step["name"].as_str().expect("name");
        let Some(row) = step_row(&fixture, step) else {
            continue;
        };
        let wants = step["connected"].as_bool().expect("connected");
        if wants != connected {
            connected = wants;
            state.handle_event(ClientEvent::Status(if wants {
                conn_client::ConnectionStatus::Connected
            } else {
                conn_client::ConnectionStatus::Reconnecting { attempt: 2 }
            }));
        }
        for thread_row in [child_row(&fixture, step["child"].as_str()), row] {
            sequence += 1;
            state.handle_event(shell(
                json!({"kind": "thread.updated", "sequence": sequence,
                "location": "active", "thread": thread_row}),
            ));
        }
        at += Duration::from_secs(1);
        state.flush_due_at(at);
        let published = state.published.get(&id).expect("published");
        assert_eq!(
            published.entries, entries,
            "{name}: the timeline is untouched"
        );
        let actual = open_state_json(&published.open_state);
        let expect = &step["expect"];
        for fact in ["goal", "activity", "unread"] {
            assert_eq!(actual[fact], expect[fact], "step {name}: {fact}");
        }
        // The shell decides whether and what kind is asked; the timeline holds the card. This
        // timeline has none, so a request only its timeline shows is not asked here.
        let confirmed =
            !step["shell"]["pendingRuntimeRequest"].is_null() || step["child"].is_string();
        if confirmed {
            for field in ["kind", "child", "requestId"] {
                assert_eq!(
                    actual["pendingRequest"][field], expect["pendingRequest"][field],
                    "step {name}: request {field}"
                );
            }
        } else {
            assert!(
                actual["pendingRequest"].is_null(),
                "step {name}: nothing asked"
            );
        }
        replayed += 1;
    }
    assert!(replayed >= 14, "the fixture's listed steps all replay");

    // Alone, without the open thread's own row: a lost and a recovered connection, then a child
    // that starts asking, each republish the open snapshot.
    let mut republished = |state: &mut PumpState, event: ClientEvent| {
        state.handle_event(event);
        at += Duration::from_secs(1);
        state.flush_due_at(at);
        state
            .published
            .get(&id)
            .expect("published")
            .open_state
            .clone()
    };
    if !connected {
        republished(
            &mut state,
            ClientEvent::Status(conn_client::ConnectionStatus::Connected),
        );
    }
    let lost = republished(
        &mut state,
        ClientEvent::Status(conn_client::ConnectionStatus::Reconnecting { attempt: 2 }),
    );
    assert_eq!(lost.activity, crate::FfiOpenActivity::Disconnected);
    let back = republished(
        &mut state,
        ClientEvent::Status(conn_client::ConnectionStatus::Connected),
    );
    assert_ne!(back.activity, crate::FfiOpenActivity::Disconnected);
    let asking = republished(
        &mut state,
        shell(json!({"kind": "thread.updated", "sequence": sequence + 1,
            "location": "active", "thread": child_row(&fixture, Some("approval"))})),
    );
    let request = asking.pending_request.expect("the child asks");
    assert!(request.child && request.kind == crate::FfiOpenRequestKind::Approval);
}
