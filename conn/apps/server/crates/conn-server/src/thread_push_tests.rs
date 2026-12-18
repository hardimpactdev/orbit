use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use conn_contract::from_json;
use conn_engine::{Engine, EngineConfig, ManualClock, ProjectConfig};
use serde_json::{Value, json};

use super::*;
use crate::auth::{AuthStore, SESSION_TTL_MS, SessionRequest};

const ROOT: &str = "/tmp/conn-thread-push-project";
const T0: u64 = 1_795_000_000_000;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let dir =
            std::env::temp_dir().join(format!("conn-thread-push-{}", conn_support::uuid_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open(dir: &TempDir, clock: &Arc<ManualClock>) -> SqliteEngine {
    let mut config = EngineConfig::new(dir.0.join("engine.sqlite"));
    config.projects = vec![ProjectConfig {
        title: "Project".into(),
        workspace_root: ROOT.into(),
    }];
    config.providers = vec![Arc::new(conn_engine::fake::FakeProvider::new(
        "claudeAgent",
    ))];
    config.clock = clock.clone();
    config.thread_push = true;
    SqliteEngine::open(config).unwrap()
}

async fn dispatch(engine: &SqliteEngine, command: Value) {
    engine
        .dispatch(from_json(command).unwrap())
        .await
        .ok()
        .unwrap();
}

async fn wait_shell<F>(
    shell: &mut conn_engine::Subscription<
        conn_contract::ShellStreamItem,
        conn_contract::GetShellSnapshotError,
    >,
    label: &str,
    mut predicate: F,
) -> Value
where
    F: FnMut(&Value) -> bool,
{
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let item = shell.recv().await.unwrap().ok().unwrap();
            let event = serde_json::to_value(item).unwrap();
            if predicate(&event) {
                return event;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for shell event: {label}"))
}

async fn create_thread(engine: &SqliteEngine, thread: &str, title: &str) {
    dispatch(
        engine,
        json!({
            "type": "thread.create", "commandId": format!("{thread}:create"), "threadId": thread,
            "projectId": SqliteEngine::project_id_for(ROOT), "title": title,
            "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-4-5"},
            "runtimeMode": "full-access", "interactionMode": "default",
            "branch": null, "worktreePath": null, "createdBy": "user", "creationSource": "web",
        }),
    )
    .await;
}

/// Creates the thread and starts its first turn, waiting until the shell records `latestRunId`.
async fn start_turn(engine: &SqliteEngine, thread: &str, title: &str) {
    let mut shell = engine
        .subscribe_shell(from_json(json!({})).unwrap())
        .await
        .unwrap();
    create_thread(engine, thread, title).await;
    dispatch(
        engine,
        json!({
            "type": "message.dispatch", "commandId": format!("{thread}:send"), "threadId": thread,
            "messageId": format!("message:{thread}"), "text": "done", "attachments": [],
            "dispatchMode": {"type": "start_immediately"}, "createdBy": "user",
            "creationSource": "web",
        }),
    )
    .await;
    wait_shell(&mut shell, "first run completed on shell", |event| {
        event["kind"] == "thread.updated"
            && event["thread"]["id"] == thread
            && event["thread"]["latestRunId"].is_string()
            && event["thread"]["status"] == "completed"
    })
    .await;
}

/// Seeds a genuinely preexisting pending row into `engine.sqlite`, simulating state left by an
/// older server release before upgrade.
fn seed_preexisting_row(
    dir: &TempDir,
    thread_id: &str,
    title: &str,
    next_attempt_ms: u64,
    attempts: u32,
) {
    let conn = rusqlite::Connection::open(dir.0.join("engine.sqlite")).unwrap();
    conn.execute(
        "INSERT INTO thread_push_outbox (thread_id, title, next_attempt_ms, attempts)
         VALUES (?1, ?2, ?3, ?4)",
        rusqlite::params![
            thread_id,
            title,
            next_attempt_ms as i64,
            i64::from(attempts)
        ],
    )
    .unwrap();
}

/// Reads exact outbox rows `(thread_id, title, next_attempt_ms, attempts)` from `engine.sqlite`.
fn raw_outbox(dir: &TempDir) -> Vec<(String, String, u64, u32)> {
    let conn = rusqlite::Connection::open(dir.0.join("engine.sqlite")).unwrap();
    let mut stmt = conn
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

/// A sender that records each thread and answers from a script, then with success.
#[derive(Default)]
struct FakeSender {
    sent: Mutex<Vec<NewThread>>,
    answers: Mutex<VecDeque<Result<(), SendError>>>,
}

impl FakeSender {
    fn answering(answers: Vec<Result<(), SendError>>) -> Arc<Self> {
        Arc::new(Self {
            answers: Mutex::new(answers.into()),
            ..Self::default()
        })
    }

    fn sent(&self) -> Vec<NewThread> {
        self.sent.lock().unwrap().clone()
    }
}

impl ThreadSender for FakeSender {
    fn record(&self, thread: NewThread) -> BoxFuture<'static, Result<(), SendError>> {
        self.sent.lock().unwrap().push(thread);
        let answer = self.answers.lock().unwrap().pop_front().unwrap_or(Ok(()));
        Box::pin(std::future::ready(answer))
    }
}

fn registered(yes: bool) -> Registered {
    Arc::new(move || Ok(yes))
}

fn transient() -> Result<(), SendError> {
    Err(SendError::RetryLater("the Gateway answered 503".into()))
}

fn thread(id: &str, title: &str) -> NewThread {
    NewThread {
        environment_id: "env-1".into(),
        thread_id: id.into(),
        title: title.into(),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_first_turn_does_not_enqueue_and_preexisting_row_reaches_gateway_once() {
    let dir = TempDir::new();
    let clock = Arc::new(ManualClock::at(T0));
    let engine = open(&dir, &clock);
    start_turn(&engine, "t1", "Fix the build").await;
    assert!(
        raw_outbox(&dir).is_empty(),
        "first turn must not create a retired outbox row"
    );

    seed_preexisting_row(&dir, "t1", "Fix the build", T0, 0);
    let sender = FakeSender::answering(vec![]);
    let pass = drain_once(&engine, sender.as_ref(), &registered(true), "env-1")
        .await
        .unwrap();
    assert_eq!((pass.sent, pass.next_due), (1, None));
    assert_eq!(sender.sent(), [thread("t1", "Fix the build")]);
    let again = drain_once(&engine, sender.as_ref(), &registered(true), "env-1")
        .await
        .unwrap();
    assert_eq!(again, Pass::default());
    assert_eq!(sender.sent().len(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn a_failed_push_is_retried_until_the_gateway_answers() {
    let dir = TempDir::new();
    let clock = Arc::new(ManualClock::at(T0));
    let engine = open(&dir, &clock);
    start_turn(&engine, "t1", "Fix the build").await;
    seed_preexisting_row(&dir, "t1", "Fix the build", T0, 0);
    let sender = FakeSender::answering(vec![transient(), transient(), transient(), transient()]);
    let mut waits = vec![];
    for _ in 0..4 {
        let now = engine.now_millis();
        let pass = drain_once(&engine, sender.as_ref(), &registered(true), "env-1")
            .await
            .unwrap();
        assert_eq!(pass.retried, 1);
        let wait = pass.next_due.unwrap() - now;
        // Not sent again before it is due.
        clock.advance(Duration::from_millis(wait - 1));
        let early = drain_once(&engine, sender.as_ref(), &registered(true), "env-1")
            .await
            .unwrap();
        assert_eq!(early.retried + early.sent, 0);
        clock.advance(Duration::from_millis(1));
        waits.push(wait / 1000);
    }
    assert_eq!(waits, [1, 5, 30, 300]);
    let pass = drain_once(&engine, sender.as_ref(), &registered(true), "env-1")
        .await
        .unwrap();
    assert_eq!((pass.sent, pass.next_due), (1, None));
    assert_eq!(sender.sent().len(), 5);
}

#[tokio::test(flavor = "current_thread")]
async fn a_push_survives_a_restart() {
    let dir = TempDir::new();
    let clock = Arc::new(ManualClock::at(T0));
    let engine = open(&dir, &clock);
    start_turn(&engine, "t1", "Fix the build").await;
    seed_preexisting_row(&dir, "t1", "Fix the build", T0, 0);
    let failing = FakeSender::answering(vec![transient()]);
    drain_once(&engine, failing.as_ref(), &registered(true), "env-1")
        .await
        .unwrap();
    engine.shutdown().await;
    drop(engine);
    clock.advance(Duration::from_secs(1));
    let engine = open(&dir, &clock);
    let sender = FakeSender::answering(vec![]);
    let pass = drain_once(&engine, sender.as_ref(), &registered(true), "env-1")
        .await
        .unwrap();
    assert_eq!(pass.sent, 1);
    assert_eq!(sender.sent(), failing.sent());
}

#[tokio::test(flavor = "current_thread")]
async fn a_final_refusal_drops_the_thread() {
    let dir = TempDir::new();
    let clock = Arc::new(ManualClock::at(T0));
    let engine = open(&dir, &clock);
    start_turn(&engine, "t1", "Fix the build").await;
    seed_preexisting_row(&dir, "t1", "Fix the build", T0, 0);
    let sender = FakeSender::answering(vec![Err(classify(422))]);
    let pass = drain_once(&engine, sender.as_ref(), &registered(true), "env-1")
        .await
        .unwrap();
    assert_eq!((pass.rejected, pass.next_due), (1, None));
}

#[tokio::test(flavor = "current_thread")]
async fn a_server_orbit_has_not_registered_calls_nothing() {
    let dir = TempDir::new();
    let clock = Arc::new(ManualClock::at(T0));
    let engine = open(&dir, &clock);
    start_turn(&engine, "t1", "Fix the build").await;
    seed_preexisting_row(&dir, "t1", "Fix the build", T0, 0);
    let sender = FakeSender::answering(vec![]);
    let pass = drain_once(&engine, sender.as_ref(), &registered(false), "env-1")
        .await
        .unwrap();
    assert_eq!((pass.unregistered, pass.sent, pass.next_due), (1, 0, None));
    assert!(sender.sent().is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn rename_refreshes_preexisting_row_without_resetting_schedule_or_re_enqueueing() {
    let dir = TempDir::new();
    let clock = Arc::new(ManualClock::at(T0));
    let engine = open(&dir, &clock);
    start_turn(&engine, "t1", "Fix the build").await;
    let scheduled_at = T0 + 5_000;
    seed_preexisting_row(&dir, "t1", "Fix the build", scheduled_at, 2);

    dispatch(
        &engine,
        json!({
            "type": "thread.metadata.update", "commandId": "t1:rename", "threadId": "t1",
            "title": "Speed up the build",
        }),
    )
    .await;
    assert_eq!(
        raw_outbox(&dir),
        vec![("t1".into(), "Speed up the build".into(), scheduled_at, 2)],
        "rename must update only title while keeping attempts and next_attempt_ms"
    );

    // Not due yet because the retry schedule was preserved.
    let sender = FakeSender::answering(vec![]);
    let early = drain_once(&engine, sender.as_ref(), &registered(true), "env-1")
        .await
        .unwrap();
    assert_eq!((early.sent, early.next_due), (0, Some(scheduled_at)));
    assert!(sender.sent().is_empty());

    clock.advance(Duration::from_millis(5_000));
    let pass = drain_once(&engine, sender.as_ref(), &registered(true), "env-1")
        .await
        .unwrap();
    assert_eq!((pass.sent, pass.next_due), (1, None));
    assert_eq!(sender.sent(), [thread("t1", "Speed up the build")]);

    // After delivery, another rename must never insert a new retired row.
    dispatch(
        &engine,
        json!({
            "type": "thread.metadata.update", "commandId": "t1:rename-2", "threadId": "t1",
            "title": "After delivery",
        }),
    )
    .await;
    assert!(raw_outbox(&dir).is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn retired_index_lifecycle_preserves_preexisting_schedules_and_creates_zero_new_jobs() {
    let dir = TempDir::new();
    let clock = Arc::new(ManualClock::at(T0));
    let engine = open(&dir, &clock);
    start_turn(&engine, "old-1", "Old One").await;
    start_turn(&engine, "old-2", "Old Two").await;
    assert!(
        raw_outbox(&dir).is_empty(),
        "new first turns must not insert retired outbox rows"
    );
    engine.shutdown().await;
    drop(engine);

    // Seed two genuinely preexisting pending rows with distinct retry schedules.
    let due1 = T0 + 5_000;
    let due2 = T0 + 30_000;
    seed_preexisting_row(&dir, "old-1", "Old One", due1, 2);
    seed_preexisting_row(&dir, "old-2", "Old Two", due2, 4);

    // Advance past both schedules so any active worker would fire immediately.
    clock.advance(Duration::from_secs(60));

    let sender = FakeSender::answering(vec![]);
    let auth = AuthStore::in_memory();
    let auth_check = registered_by(auth.clone());
    let engine = Arc::new(open(&dir, &clock));

    // Unregistered -> registered -> unregistered -> registered: worker stays dormant before
    // either registration branch and never inspects or discards preexisting rows.
    assert!(!auth_check().unwrap());
    assert!(
        spawn(
            engine.clone(),
            sender.clone(),
            auth_check.clone(),
            "env-1".into()
        )
        .is_none()
    );
    let first_reg = auth
        .issue_session(SessionRequest {
            scopes: vec!["orchestration:read".into()],
            label: Some(REGISTRATION_LABEL.into()),
            subject: None,
            ttl_ms: SESSION_TTL_MS,
        })
        .unwrap();
    assert!(auth_check().unwrap());
    assert!(
        spawn(
            engine.clone(),
            sender.clone(),
            auth_check.clone(),
            "env-1".into()
        )
        .is_none()
    );
    auth.revoke_session(None, &first_reg.principal.session_id)
        .unwrap()
        .unwrap();
    assert!(!auth_check().unwrap());
    assert!(
        spawn(
            engine.clone(),
            sender.clone(),
            auth_check.clone(),
            "env-1".into()
        )
        .is_none()
    );
    auth.issue_session(SessionRequest {
        scopes: vec!["orchestration:read".into()],
        label: Some(REGISTRATION_LABEL.into()),
        subject: None,
        ttl_ms: SESSION_TTL_MS,
    })
    .unwrap();
    assert!(auth_check().unwrap());
    assert!(
        spawn(
            engine.clone(),
            sender.clone(),
            auth_check.clone(),
            "env-1".into()
        )
        .is_none()
    );
    let never_called_reg: Registered =
        Arc::new(|| panic!("dormant spawn must stop before calling the registration check"));
    assert!(
        spawn(
            engine.clone(),
            sender.clone(),
            never_called_reg,
            "env-1".into()
        )
        .is_none()
    );

    let mut shell = engine
        .subscribe_shell(from_json(json!({})).unwrap())
        .await
        .unwrap();

    // Update preexisting threads: title refreshes on eligible changes while preserving schedule.
    dispatch(
        &engine,
        json!({
            "type": "thread.metadata.update", "commandId": "old-1:rename", "threadId": "old-1",
            "title": "Old One Latest",
        }),
    )
    .await;
    wait_shell(&mut shell, "old-1 rename on shell", |event| {
        event["kind"] == "thread.updated"
            && event["thread"]["id"] == "old-1"
            && event["thread"]["title"] == "Old One Latest"
    })
    .await;

    dispatch(
        &engine,
        json!({
            "type": "thread.archive", "commandId": "old-2:archive", "threadId": "old-2",
        }),
    )
    .await;
    wait_shell(&mut shell, "old-2 archive on shell", |event| {
        event["kind"] == "thread.updated"
            && event["location"] == "archive"
            && event["thread"]["id"] == "old-2"
    })
    .await;
    dispatch(
        &engine,
        json!({
            "type": "thread.metadata.update", "commandId": "old-2:rename-archived",
            "threadId": "old-2", "title": "Old Two Latest",
        }),
    )
    .await;
    // While archived, preexisting outbox row keeps its prior eligible title and schedule.
    assert_eq!(
        raw_outbox(&dir),
        vec![
            ("old-1".into(), "Old One Latest".into(), due1, 2),
            ("old-2".into(), "Old Two".into(), due2, 4),
        ]
    );
    dispatch(
        &engine,
        json!({
            "type": "thread.unarchive", "commandId": "old-2:unarchive", "threadId": "old-2",
        }),
    )
    .await;
    wait_shell(&mut shell, "old-2 unarchive on shell", |event| {
        event["kind"] == "thread.updated"
            && event["location"] == "active"
            && event["thread"]["id"] == "old-2"
            && event["thread"]["title"] == "Old Two Latest"
    })
    .await;

    // New thread lifecycle: create, first turn, rename, archive, unarchive, delete.
    start_turn(&engine, "new-1", "New One").await;
    dispatch(
        &engine,
        json!({
            "type": "thread.metadata.update", "commandId": "new-1:rename", "threadId": "new-1",
            "title": "New One Latest",
        }),
    )
    .await;
    wait_shell(&mut shell, "new-1 rename on shell", |event| {
        event["kind"] == "thread.updated"
            && event["thread"]["id"] == "new-1"
            && event["thread"]["title"] == "New One Latest"
    })
    .await;

    start_turn(&engine, "new-2", "New Two").await;
    dispatch(
        &engine,
        json!({
            "type": "thread.metadata.update", "commandId": "new-2:rename", "threadId": "new-2",
            "title": "New Two Latest",
        }),
    )
    .await;
    dispatch(
        &engine,
        json!({
            "type": "thread.archive", "commandId": "new-2:archive", "threadId": "new-2",
        }),
    )
    .await;
    wait_shell(&mut shell, "new-2 archive on shell", |event| {
        event["kind"] == "thread.updated"
            && event["location"] == "archive"
            && event["thread"]["id"] == "new-2"
    })
    .await;
    dispatch(
        &engine,
        json!({
            "type": "thread.unarchive", "commandId": "new-2:unarchive", "threadId": "new-2",
        }),
    )
    .await;
    dispatch(
        &engine,
        json!({
            "type": "thread.delete", "commandId": "new-2:delete", "threadId": "new-2",
        }),
    )
    .await;
    wait_shell(&mut shell, "new-2 delete on shell", |event| {
        event["kind"] == "thread.removed" && event["threadId"] == "new-2"
    })
    .await;

    drop(shell);
    engine.shutdown().await;
    drop(engine);

    // Restart and reconnect: zero new rows, unchanged preexisting schedules, latest local titles.
    let engine = Arc::new(open(&dir, &clock));
    assert!(
        spawn(
            engine.clone(),
            sender.clone(),
            registered(false),
            "env-1".into()
        )
        .is_none()
    );
    assert!(
        spawn(
            engine.clone(),
            sender.clone(),
            auth_check.clone(),
            "env-1".into()
        )
        .is_none()
    );

    assert_eq!(
        raw_outbox(&dir),
        vec![
            ("old-1".into(), "Old One Latest".into(), due1, 2),
            ("old-2".into(), "Old Two Latest".into(), due2, 4),
        ]
    );
    let mut reconnected = engine
        .subscribe_shell(from_json(json!({})).unwrap())
        .await
        .unwrap();
    let snapshot = serde_json::to_value(reconnected.recv().await.unwrap().ok().unwrap()).unwrap();
    let threads = snapshot["snapshot"]["threads"].as_array().unwrap();
    let title_of = |id: &str| {
        threads
            .iter()
            .find(|row| row["id"] == id)
            .and_then(|row| row["title"].as_str())
            .map(str::to_owned)
    };
    assert_eq!(title_of("old-1").as_deref(), Some("Old One Latest"));
    assert_eq!(title_of("old-2").as_deref(), Some("Old Two Latest"));
    assert_eq!(title_of("new-1").as_deref(), Some("New One Latest"));
    assert_eq!(title_of("new-2"), None);
    assert!(
        sender.sent().is_empty(),
        "zero outbound calls while dormant"
    );

    // Simulate rollback on disposable state with a recording sender (synthetic fixtures only):
    // only the two preexisting pending rows are drained, with their latest eligible titles.
    let pass = drain_once(&engine, sender.as_ref(), &auth_check, "env-1")
        .await
        .unwrap();
    assert_eq!((pass.sent, pass.next_due), (2, None));
    assert_eq!(
        sender.sent(),
        [
            thread("old-1", "Old One Latest"),
            thread("old-2", "Old Two Latest"),
        ]
    );
    assert!(raw_outbox(&dir).is_empty());

    // Subsequent renames still create zero new jobs.
    dispatch(
        &engine,
        json!({
            "type": "thread.metadata.update", "commandId": "new-1:rename-after-rollback",
            "threadId": "new-1", "title": "New One Final",
        }),
    )
    .await;
    assert!(raw_outbox(&dir).is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn non_native_host_with_thread_push_off_creates_no_jobs_and_leaves_preexisting_rows() {
    let dir = TempDir::new();
    let clock = Arc::new(ManualClock::at(T0));
    let mut config = EngineConfig::new(dir.0.join("engine.sqlite"));
    config.projects = vec![ProjectConfig {
        title: "Project".into(),
        workspace_root: ROOT.into(),
    }];
    config.providers = vec![Arc::new(conn_engine::fake::FakeProvider::new(
        "claudeAgent",
    ))];
    config.clock = clock.clone();
    config.thread_push = false;
    let engine = Arc::new(SqliteEngine::open(config).unwrap());
    let sender = FakeSender::answering(vec![]);
    assert!(
        spawn(
            engine.clone(),
            sender.clone(),
            registered(true),
            "env-1".into()
        )
        .is_none()
    );

    start_turn(&engine, "m1", "Managed One").await;
    dispatch(
        &engine,
        json!({
            "type": "thread.metadata.update", "commandId": "m1:rename", "threadId": "m1",
            "title": "Managed Renamed",
        }),
    )
    .await;
    assert!(raw_outbox(&dir).is_empty());

    let scheduled_at = T0 + 9_000;
    seed_preexisting_row(&dir, "m1", "Preexisting", scheduled_at, 3);
    dispatch(
        &engine,
        json!({
            "type": "thread.metadata.update", "commandId": "m1:rename-2", "threadId": "m1",
            "title": "Managed Renamed Again",
        }),
    )
    .await;
    assert_eq!(
        raw_outbox(&dir),
        vec![("m1".into(), "Preexisting".into(), scheduled_at, 3)]
    );
    assert!(sender.sent().is_empty());
}

#[test]
fn the_gateway_is_the_override_then_the_saved_address_then_the_default() {
    let cases = [
        (None, None, "https://gateway.orbit"),
        (Some(" "), Some("garbage"), "https://gateway.orbit"),
        (
            None,
            Some("http://10.44.0.1:8080/\n"),
            "http://10.44.0.1:8080",
        ),
        (
            Some("https://other.orbit/"),
            Some("http://10.44.0.1:8080"),
            "https://other.orbit",
        ),
        (
            Some("ftp://x"),
            Some("https://saved.orbit"),
            "https://saved.orbit",
        ),
    ];
    for (env, file, want) in cases {
        assert_eq!(pick_gateway(env, file), want, "env {env:?}, file {file:?}");
    }
}

/// A Gateway address saved by an earlier link is still read, and nothing here writes it.
#[test]
fn a_gateway_saved_by_an_earlier_link_is_still_read() {
    let dir = TempDir::new();
    assert!(!dir.0.join(GATEWAY_FILE).exists());
    std::fs::write(dir.0.join(GATEWAY_FILE), "http://10.44.0.1:8080/\n").unwrap();
    let saved = std::fs::read_to_string(dir.0.join(GATEWAY_FILE)).unwrap();
    assert_eq!(pick_gateway(None, Some(&saved)), "http://10.44.0.1:8080");
    // The override still wins, and a file that holds no address falls back to the default.
    assert_eq!(
        pick_gateway(Some("https://gw.example/"), Some(&saved)),
        "https://gw.example"
    );
    assert_eq!(
        pick_gateway(None, Some("not a url")),
        crate::orbit_link::DEFAULT_GATEWAY_URL
    );
}

#[test]
fn a_registration_is_a_live_session_labeled_for_the_gateway() {
    let store = AuthStore::in_memory();
    let check = registered_by(store.clone());
    let issue = |label: Option<&str>| {
        store
            .issue_session(SessionRequest {
                scopes: vec!["orchestration:read".into()],
                label: label.map(str::to_owned),
                subject: None,
                ttl_ms: SESSION_TTL_MS,
            })
            .unwrap()
    };
    assert!(!check().expect("check"));
    issue(None);
    issue(Some("Some phone"));
    assert!(!check().expect("check"), "only the Gateway's label counts");
    let gateway = issue(Some(REGISTRATION_LABEL));
    assert!(check().expect("check"));
    store
        .revoke_session(None, &gateway.principal.session_id)
        .unwrap()
        .unwrap();
    assert!(
        !check().expect("check"),
        "a revoked session no longer counts"
    );
}

#[test]
fn only_a_passing_refusal_is_retried() {
    for status in [401, 403, 404, 408, 409, 423, 425, 429, 500, 502, 503] {
        assert!(
            matches!(classify(status), SendError::RetryLater(_)),
            "{status}"
        );
    }
    for status in [400, 405, 410, 413, 422] {
        assert!(
            matches!(classify(status), SendError::Rejected(_)),
            "{status}"
        );
    }
}

#[test]
fn the_request_is_the_gateways_thread_record() {
    let (url, body) = request(
        "https://gateway.orbit",
        &NewThread {
            environment_id: "80d960ee-87c0-4a13-8a79-96617f4a5173".into(),
            thread_id: "t/1".into(),
            title: "Fix \"it\"".into(),
        },
    );
    assert_eq!(
        url,
        "https://gateway.orbit/api/v1/conn/environments/80d960ee-87c0-4a13-8a79-96617f4a5173/threads"
    );
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body, json!({"thread_id": "t/1", "title": "Fix \"it\""}));
}

/// The HTTP sender posts the JSON body to a stand-in Gateway on loopback, whose address comes
/// from the saved state file; a refusal that may pass is a retry.
#[tokio::test(flavor = "current_thread")]
async fn http_sender_posts_the_record_to_the_saved_gateway() {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let gateway = std::thread::spawn(move || {
        let mut requests = Vec::new();
        for status in ["404 Not Found", "201 Created"] {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut chunk = [0_u8; 1024];
            loop {
                let read = stream.read(&mut chunk).unwrap();
                request.extend_from_slice(&chunk[..read]);
                let text = String::from_utf8_lossy(&request).into_owned();
                let length = text
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length: ")?
                            .parse()
                            .ok()
                    })
                    .unwrap_or(0_usize);
                if text
                    .split_once("\r\n\r\n")
                    .is_some_and(|(_, body)| body.len() >= length)
                {
                    break;
                }
            }
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 {status}\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{{}}"
                    )
                    .as_bytes(),
                )
                .unwrap();
            requests.push(String::from_utf8(request).unwrap());
        }
        requests
    });
    let dir = TempDir::new();
    std::fs::write(dir.0.join(GATEWAY_FILE), format!("{base}\n")).unwrap();
    let sender = HttpSender::new(dir.0.clone());
    assert!(matches!(
        sender.record(thread("t1", "Fix the build")).await,
        Err(SendError::RetryLater(_))
    ));
    assert_eq!(sender.record(thread("t1", "Fix the build")).await, Ok(()));
    let requests = gateway.join().unwrap();
    let (head, body) = requests[1].split_once("\r\n\r\n").unwrap();
    assert!(
        head.starts_with("POST /api/v1/conn/environments/env-1/threads HTTP/1.1"),
        "{head}"
    );
    assert!(
        head.to_ascii_lowercase()
            .contains("content-type: application/json")
    );
    assert_eq!(
        serde_json::from_str::<Value>(body).unwrap(),
        json!({"thread_id": "t1", "title": "Fix the build"})
    );
}

#[test]
fn backoff_waits_one_five_thirty_seconds_then_five_minutes() {
    let waits: Vec<u64> = (0..7).map(|n| backoff(n).as_secs()).collect();
    assert_eq!(waits, [1, 1, 5, 30, 300, 300, 300]);
}

/// Every attention row, column by column as SQL text, in table then rowid order.
fn raw_attention(dir: &TempDir) -> Vec<String> {
    let conn = rusqlite::Connection::open(dir.0.join("engine.sqlite")).unwrap();
    let mut rows = Vec::new();
    for sql in [
        "SELECT 'outbox|' || quote(id) || '|' || quote(event_id) || '|' || quote(type) || '|' ||
           quote(kind) || '|' || quote(thread_id) || '|' || quote(request_id) || '|' ||
           quote(occurred_at) || '|' || quote(thread_title) || '|' || quote(created_ms) || '|' ||
           quote(next_attempt_ms) || '|' || quote(attempts) FROM attention_outbox ORDER BY id",
        "SELECT 'sent|' || quote(thread_id) || '|' || quote(key) || '|' || quote(request_id) ||
           '|' || quote(sent_ms) || '|' || quote(cleared) FROM attention_sent
           ORDER BY thread_id, key",
        "SELECT 'schema|' || name || '|' || COALESCE(sql, '') FROM sqlite_master
           WHERE name LIKE 'attention_%' ORDER BY name",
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

/// Plan 227, 2D-3: a store an older release left with unsent attention rows. Station starts
/// on it twice, files, renames and runs a thread each time, and drains its outbound queue
/// through a recording sender. Nothing is sent, no pass has work left (no retry loop), and the
/// attention rows stay byte for byte.
#[tokio::test(flavor = "current_thread")]
async fn historical_attention_rows_send_nothing_across_restarts() {
    let dir = TempDir::new();
    let clock = Arc::new(ManualClock::at(T0));
    // The first open makes the schema; the rows come from "an older release".
    let engine = open(&dir, &clock);
    engine.shutdown().await;
    drop(engine);
    {
        let conn = rusqlite::Connection::open(dir.0.join("engine.sqlite")).unwrap();
        conn.execute_batch(
            "INSERT INTO attention_outbox (event_id, type, kind, thread_id, request_id,
               occurred_at, thread_title, created_ms, next_attempt_ms, attempts) VALUES
             ('01JOLD00000000000000000001', 'attention', 'approval', 'old', 'q0',
              '2026-11-01T00:00:00.000Z', 'Old title', 1, 0, 0),
             ('01JOLD00000000000000000002', 'attention', 'turn_finished', 'old', NULL,
              '2026-11-01T00:00:01.000Z', 'Old title', 2, 1795000000500, 3),
             ('01JOLD00000000000000000003', 'attention_cleared', NULL, 'old', 'q0',
              '2026-11-01T00:00:02.000Z', NULL, 3, 0, 0);
             INSERT INTO attention_sent (thread_id, key, request_id, sent_ms, cleared) VALUES
             ('old', 'approval:q0', 'q0', 1, 1);",
        )
        .unwrap();
    }
    let before = raw_attention(&dir);
    assert_eq!(
        before.iter().filter(|r| r.starts_with("outbox|")).count(),
        3
    );
    assert_eq!(before.iter().filter(|r| r.starts_with("sent|")).count(), 1);

    let sender = FakeSender::answering(vec![]);
    for start in 0..2 {
        let engine = open(&dir, &clock);
        let id = format!("t{start}");
        start_turn(&engine, &id, "Fix the build").await;
        dispatch(
            &engine,
            json!({
                "type": "thread.metadata.update", "commandId": format!("{id}:rename"),
                "threadId": id, "title": "Speed up the build",
            }),
        )
        .await;
        clock.advance(Duration::from_secs(2 * 60 * 60));
        let pass = drain_once(&engine, sender.as_ref(), &registered(true), "env-1")
            .await
            .unwrap();
        assert_eq!(
            pass,
            Pass::default(),
            "start {start}: nothing due, nothing waits"
        );
        engine.shutdown().await;
        drop(engine);
        assert_eq!(raw_attention(&dir), before, "after start {start}");
    }
    assert!(sender.sent().is_empty(), "{:?}", sender.sent());
    assert!(raw_outbox(&dir).is_empty());
}
