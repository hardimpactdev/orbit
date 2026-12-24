//! The sweep on real temporary profiles, with real conversation databases and locks.

use std::cell::Cell;
use std::fs;

use conn_provider::NativeConversation;

use super::*;
use crate::antigravity_slot::{Held, thread_slot};

const INSTANCE: &str = "antigravity";
const DAY: Duration = Duration::from_secs(86_400);
/// Every account file and setting the instances share, with synthetic values.
const SHARED: [(&str, &str); 6] = [
    ("antigravity-oauth-token", "synthetic-oauth-secret"),
    ("acp_token.json", "{\"token\":\"synthetic-acp-secret\"}"),
    ("installation_id", "synthetic-install"),
    (
        "mcp_oauth_tokens.json",
        "{\"mcp\":\"synthetic-mcp-secret\"}",
    ),
    ("plugin_data/plugin/state.json", "{\"p\":1}"),
    ("settings.json", "{\"s\":1}"),
];

struct Fixture {
    state: PathBuf,
    now: SystemTime,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.state);
    }
}

fn millis(at: SystemTime) -> i64 {
    at.duration_since(UNIX_EPOCH).unwrap().as_millis() as i64
}

fn thread(id: &str, state: RetentionState, conversations: &[&str]) -> ThreadRetention {
    ThreadRetention {
        thread_id: id.into(),
        generation: 2,
        state,
        pruned_at_ms: Some(millis(SystemTime::now())),
        conversations: conversations
            .iter()
            .map(|id| NativeConversation {
                provider_instance_id: INSTANCE.into(),
                native_id: (*id).into(),
            })
            .collect(),
    }
}

/// A database as agy keeps it: write-ahead log on, one row per step.
fn database_with(path: &Path, steps: i64) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let db = Connection::open(path).unwrap();
    db.execute_batch(
        "PRAGMA journal_mode = WAL;
         CREATE TABLE IF NOT EXISTS steps (idx INTEGER PRIMARY KEY, step_type INTEGER);",
    )
    .unwrap();
    for idx in 0..steps {
        db.execute("INSERT OR IGNORE INTO steps VALUES (?1, 15)", [idx])
            .unwrap();
    }
}

impl Fixture {
    fn new(name: &str) -> Self {
        let state =
            std::env::temp_dir().join(format!("conn-agy-sweep-{name}-{}", conn_support::uuid_v4()));
        let fixture = Self {
            state,
            now: SystemTime::now(),
        };
        for (file, body) in SHARED {
            fixture.write(&fixture.legacy().join(file), body, 40);
        }
        fixture
    }

    fn profile(&self) -> PathBuf {
        antigravity::directories(&self.state, INSTANCE).profile
    }

    fn legacy(&self) -> PathBuf {
        self.profile().join(LEGACY)
    }

    fn slot(&self, thread: &str) -> PathBuf {
        thread_slot(&self.profile(), thread).dir
    }

    fn age(&self, path: &Path, days: u32) {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(self.now - DAY * days)
            .unwrap();
    }

    fn write(&self, path: &Path, body: &str, days: u32) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
        self.age(path, days);
    }

    /// A conversation with a brain in an app-data folder, `days` old.
    fn conversation(&self, app_data: &Path, id: &str, steps: i64, days: u32) {
        let file = |suffix: &str| app_data.join("conversations").join(format!("{id}{suffix}"));
        database_with(&file(".db"), steps);
        self.write(&file(".meta"), "{}", days);
        self.write(
            &app_data.join(format!("brain/{id}/notes.md")),
            "notes",
            days,
        );
        self.age(&file(".db"), days);
    }

    fn subagent(&self, app_data: &Path, parent: &str, child: &str) {
        let list = app_data.join(format!("brain/{parent}/.system_generated/subagents"));
        self.write(&list.join(format!("{child}.json")), "{}", 30);
    }

    fn sweep(&self, threads: &[ThreadRetention]) -> AntigravitySweep {
        sweep_antigravity(&self.state, &|| Ok(Some(self.evidence(threads)))).unwrap()
    }

    fn evidence(&self, threads: &[ThreadRetention]) -> RetentionEvidence {
        RetentionEvidence {
            cutoff_ms: millis(self.now - DAY * 14),
            threads: threads.to_vec(),
        }
    }

    fn assert_shared_untouched(&self) {
        for (file, body) in SHARED {
            assert_eq!(fs::read_to_string(self.legacy().join(file)).unwrap(), body);
        }
    }
}

fn has(app_data: &Path, id: &str) -> bool {
    app_data.join(format!("conversations/{id}.db")).exists()
}

#[test]
fn a_deleted_threads_slot_goes_after_its_process_and_keeps_its_lock_file() {
    let f = Fixture::new("delete");
    for name in ["gone", "sibling"] {
        Held::acquire(&f.profile(), thread_slot(&f.profile(), name))
            .unwrap()
            .release();
        f.conversation(&f.slot(name), name, 3, 1);
    }
    let disposable = f.profile().join("disposable/one/file");
    f.write(&disposable, "x", 40);
    // agy replaced this link just before it ended without a reconcile.
    let link = f.slot("gone").join("acp_token.json");
    fs::remove_file(&link).unwrap();
    fs::write(&link, "synthetic-newer-secret").unwrap();

    let held = Held::acquire(&f.profile(), thread_slot(&f.profile(), "gone")).unwrap();
    // The acquire moved the newer token on already; replace the link once more.
    fs::remove_file(&link).unwrap();
    fs::write(&link, "synthetic-newest-secret").unwrap();
    let lock = fs::metadata(f.slot("gone").join(".conn.lock")).unwrap();
    let error = remove_thread_slots(&f.state, "gone").unwrap_err();
    assert_eq!(
        error,
        "an Antigravity process still uses the thread's folder"
    );
    assert!(has(&f.slot("gone"), "gone"), "a held slot stays whole");

    drop(held);
    remove_thread_slots(&f.state, "gone").unwrap();
    let left: Vec<_> = fs::read_dir(f.slot("gone"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(left, [".conn.lock"]);
    let after = fs::metadata(f.slot("gone").join(".conn.lock")).unwrap();
    use std::os::unix::fs::MetadataExt;
    assert_eq!(lock.ino(), after.ino(), "the same lock file");
    assert!(has(&f.slot("sibling"), "sibling"));
    assert!(disposable.exists());
    assert_eq!(
        fs::read_to_string(f.legacy().join("acp_token.json")).unwrap(),
        "synthetic-newest-secret",
        "the newest sign-in moved to the shared folder"
    );
    remove_thread_slots(&f.state, "gone").unwrap();
    remove_thread_slots(&f.state, "never-had-one").unwrap();
    // The slot serves a later process.
    Held::acquire(&f.profile(), thread_slot(&f.profile(), "gone"))
        .unwrap()
        .release();
}

#[test]
fn a_cleanup_holds_the_lock_a_process_waits_for() {
    let f = Fixture::new("serialize");
    f.conversation(&f.slot("t"), "c", 1, 30);
    let cleanup = CleanupLock::acquire(&f.profile(), "t").unwrap().unwrap();
    let profile = f.profile();
    let boot = std::thread::spawn(move || {
        Held::acquire(&profile, thread_slot(&profile, "t"))
            .unwrap()
            .release();
    });
    std::thread::sleep(Duration::from_millis(150));
    assert!(!boot.is_finished(), "the boot waits");
    cleanup.empty().unwrap();
    drop(cleanup);
    boot.join().unwrap();
    assert!(!has(&f.slot("t"), "c"));
    assert!(f.slot("t").join("settings.json").exists());
}

#[test]
fn the_sweep_empties_gone_slots_and_retries_a_busy_one() {
    let f = Fixture::new("slots");
    let states = [
        ("expired", RetentionState::Expired),
        ("deleted", RetentionState::Deleted),
        ("busy", RetentionState::Deleted),
        ("quiet", RetentionState::Quiet),
        ("protected", RetentionState::Protected),
    ];
    for (name, _) in states {
        f.conversation(&f.slot(name), name, 2, 30);
    }
    f.conversation(&f.slot("unknown"), "unknown", 2, 300);
    // A folder that leads somewhere else is not a slot.
    let outside = f.state.join("outside");
    f.conversation(&outside, "outside", 2, 30);
    std::os::unix::fs::symlink(&outside, f.slot("linked")).unwrap();
    let mut threads: Vec<_> = states
        .iter()
        .map(|(name, state)| thread(name, *state, &[name]))
        .collect();
    threads.push(thread("linked", RetentionState::Deleted, &["linked"]));

    let held = Held::acquire(&f.profile(), thread_slot(&f.profile(), "busy")).unwrap();
    let report = f.sweep(&threads);
    assert_eq!(
        (report.slots_removed, report.busy, report.failed),
        (2, 1, 0)
    );
    assert!(report.bytes_freed > 0);
    for (name, stays) in [
        ("expired", false),
        ("deleted", false),
        ("busy", true),
        ("quiet", true),
        ("protected", true),
        ("unknown", true),
    ] {
        assert_eq!(has(&f.slot(name), name), stays, "{name}");
    }
    assert!(has(&outside, "outside"));

    drop(held);
    let report = f.sweep(&threads);
    assert_eq!((report.slots_removed, report.busy), (1, 0));
    assert_eq!(
        f.sweep(&threads),
        AntigravitySweep::default(),
        "nothing left"
    );
    f.assert_shared_untouched();
}

#[test]
fn a_thread_that_comes_back_during_the_sweep_keeps_its_slot() {
    let f = Fixture::new("revival");
    f.conversation(&f.slot("t"), "c", 2, 30);
    let expired = thread("t", RetentionState::Expired, &["c"]);
    let reads = Cell::new(0);
    let with = |second: ThreadRetention| {
        reads.set(0);
        sweep_antigravity(&f.state, &|| {
            reads.set(reads.get() + 1);
            let now = if reads.get() == 1 { &expired } else { &second };
            Ok(Some(f.evidence(std::slice::from_ref(now))))
        })
        .unwrap()
    };
    let report = with(thread("t", RetentionState::Protected, &["c"]));
    assert_eq!((report.slots_removed, reads.get()), (0, 2));
    let mut next = expired.clone();
    next.generation += 1;
    assert_eq!(
        with(next).slots_removed,
        0,
        "another expiry than the one read"
    );
    // A conversation written after the pruning is not what expired.
    let mut earlier = expired.clone();
    earlier.pruned_at_ms = Some(millis(f.now - DAY * 40));
    assert_eq!(with(earlier).slots_removed, 0);
    assert!(has(&f.slot("t"), "c"));
    assert_eq!(with(expired.clone()).slots_removed, 1);
    // Unreadable evidence, or none, removes nothing.
    f.conversation(&f.slot("t"), "c", 2, 30);
    assert!(sweep_antigravity(&f.state, &|| Err("unreadable".into())).is_err());
    sweep_antigravity(&f.state, &|| Ok(None)).unwrap();
    assert!(has(&f.slot("t"), "c"));
}

#[test]
fn only_stale_generated_files_of_a_quiet_threads_own_conversations_go() {
    let f = Fixture::new("generated");
    let slot = f.slot("quiet");
    let generated = |slot: &Path, id: &str, file: &str| {
        slot.join(format!("brain/{id}/.system_generated/{file}"))
    };
    for id in ["own", "child", "foreign", "unnamed"] {
        f.conversation(&slot, id, 2, 30);
        for file in ["logs/old.jsonl", "steps/7/output.txt", "tasks/task-1.log"] {
            f.write(&generated(&slot, id, file), "generated", 30);
        }
        f.write(&generated(&slot, id, "logs/new.jsonl"), "generated", 2);
        f.write(&generated(&slot, id, "messages/m.json"), "{}", 30);
    }
    f.subagent(&slot, "own", "child");
    // Links in and in place of generated folders lead to files that stay.
    let outside = f.state.join("outside.txt");
    f.write(&outside, "keep", 30);
    f.write(&f.state.join("elsewhere/keep.txt"), "keep", 30);
    std::os::unix::fs::symlink(&outside, generated(&slot, "own", "logs/link")).unwrap();
    let steps = generated(&slot, "child", "steps");
    fs::remove_dir_all(&steps).unwrap();
    std::os::unix::fs::symlink(f.state.join("elsewhere"), &steps).unwrap();
    let kept = f.slot("protected");
    f.conversation(&kept, "p", 2, 30);
    f.write(&generated(&kept, "p", "logs/old.jsonl"), "generated", 30);

    let threads = [
        thread("quiet", RetentionState::Quiet, &["own", "foreign"]),
        thread("protected", RetentionState::Protected, &["p", "foreign"]),
    ];
    let held = Held::acquire(&f.profile(), thread_slot(&f.profile(), "quiet")).unwrap();
    let report = f.sweep(&threads);
    assert_eq!((report.generated_files_removed, report.busy), (0, 1));
    drop(held);
    let report = f.sweep(&threads);
    assert_eq!((report.generated_files_removed, report.failed), (5, 0));
    for (id, stays) in [
        ("own", false),
        ("child", false),
        ("foreign", true),
        ("unnamed", true),
    ] {
        assert_eq!(
            generated(&slot, id, "logs/old.jsonl").exists(),
            stays,
            "{id}"
        );
        assert_eq!(
            generated(&slot, id, "tasks/task-1.log").exists(),
            stays,
            "{id}"
        );
        assert!(generated(&slot, id, "logs/new.jsonl").exists(), "{id}");
        assert!(generated(&slot, id, "messages/m.json").exists(), "{id}");
        assert!(slot.join(format!("brain/{id}/notes.md")).exists(), "{id}");
        assert_eq!(
            crate::antigravity_work::last_step(&slot, id),
            Some(1),
            "{id}"
        );
    }
    assert!(generated(&kept, "p", "logs/old.jsonl").exists());
    assert!(outside.exists() && f.state.join("elsewhere/keep.txt").exists());
    assert_eq!(f.sweep(&threads), AntigravitySweep::default());
}

#[test]
fn a_legacy_conversation_goes_only_after_a_complete_copy_or_a_proven_expiry() {
    let f = Fixture::new("legacy");
    let legacy = f.legacy();
    let threads = [
        thread("migrated", RetentionState::Quiet, &["copied"]),
        thread("partial", RetentionState::Quiet, &["short"]),
        thread("no-child", RetentionState::Quiet, &["lone"]),
        thread("unread", RetentionState::Quiet, &["never"]),
        thread("gone", RetentionState::Expired, &["expired", "both"]),
        thread("gone-too", RetentionState::Deleted, &["fresh", "open"]),
        thread("pinned", RetentionState::Protected, &["both", "safe"]),
    ];
    for id in [
        "copied",
        "copied-sub",
        "short",
        "lone",
        "lone-sub",
        "never",
        "expired",
        "expired-sub",
        "both",
        "open",
        "safe",
        "orphan",
    ] {
        f.conversation(&legacy, id, 4, 30);
    }
    f.conversation(&legacy, "fresh", 4, 2);
    for (parent, child) in [
        ("copied", "copied-sub"),
        ("lone", "lone-sub"),
        ("expired", "expired-sub"),
    ] {
        f.subagent(&legacy, parent, child);
    }
    f.write(
        &legacy.join("brain/expired/.system_generated/logs/t.jsonl"),
        "x",
        30,
    );
    // The resume's own copies. One went on since, one is cut short, one lacks a subagent.
    for (name, id) in [
        ("migrated", "copied"),
        ("partial", "short"),
        ("no-child", "lone"),
        ("pinned", "safe"),
    ] {
        fs::create_dir_all(f.slot(name)).unwrap();
        assert!(antigravity_slot::migrate(&legacy, &f.slot(name), id).unwrap());
    }
    database_with(&f.slot("migrated").join("conversations/copied.db"), 9);
    Connection::open(f.slot("partial").join("conversations/short.db"))
        .unwrap()
        .execute("DELETE FROM steps WHERE idx = 3", [])
        .unwrap();
    fs::remove_file(f.slot("no-child").join("conversations/lone-sub.db")).unwrap();
    // A deleted thread's conversation another process still has open.
    let open = Connection::open(legacy.join("conversations/open.db")).unwrap();
    let _: i64 = open
        .query_row("SELECT count(*) FROM steps", [], |r| r.get(0))
        .unwrap();
    for id in ["open", "copied", "short", "lone", "lone-sub", "safe"] {
        f.age(&legacy.join(format!("conversations/{id}.db")), 30);
    }
    // A brain that is a link, of a thread that is gone.
    let outside = f.state.join("outside-brain");
    f.write(&outside.join("keep.md"), "keep", 30);
    f.conversation(&legacy, "linked", 4, 30);
    fs::remove_dir_all(legacy.join("brain/linked")).unwrap();
    std::os::unix::fs::symlink(&outside, legacy.join("brain/linked")).unwrap();
    let mut threads = threads.to_vec();
    threads.push(thread("gone-link", RetentionState::Deleted, &["linked"]));

    let report = f.sweep(&threads);
    let gone = ["copied", "copied-sub", "expired", "expired-sub"];
    for id in gone {
        assert!(paths_of(&legacy, id).iter().all(|p| !p.exists()), "{id}");
    }
    for id in [
        "short", "lone", "lone-sub", "never", "both", "fresh", "open", "safe", "orphan", "linked",
    ] {
        assert!(has(&legacy, id), "{id} stays");
    }
    for id in [
        "short", "lone", "never", "both", "fresh", "open", "safe", "orphan",
    ] {
        assert!(legacy.join(format!("brain/{id}/notes.md")).exists(), "{id}");
    }
    assert!(outside.join("keep.md").exists());
    assert_eq!(report.legacy_conversations_removed, gone.len());
    assert_eq!(
        (report.busy, report.failed),
        (1, 0),
        "only the open one is in use"
    );
    assert_eq!(
        crate::antigravity_work::last_step(&f.slot("migrated"), "copied"),
        Some(8),
        "the thread resumes from its own copy"
    );

    drop(open);
    f.age(&legacy.join("conversations/open.db"), 30);
    let report = f.sweep(&threads);
    assert_eq!((report.legacy_conversations_removed, report.busy), (1, 0));
    assert!(!has(&legacy, "open"));
    f.assert_shared_untouched();
}

#[test]
fn shared_logs_are_bounded_by_age_and_count_and_keep_the_live_ones() {
    let f = Fixture::new("logs");
    let dir = f.legacy().join("log");
    let live = antigravity::profile_mcp_log_file(&f.profile());
    f.write(&live, "live", 40);
    let running = antigravity::LiveLog::new(&live);
    f.write(&dir.join("acp-server-t3-old.log"), "old", 15);
    for n in 0..MAX_LOGS + 3 {
        let log = dir.join(format!("acp-server-t3-{n}.log"));
        f.write(&log, "log", 0);
        let at = f.now - Duration::from_secs(60 * n as u64);
        fs::File::options()
            .write(true)
            .open(&log)
            .unwrap()
            .set_modified(at)
            .unwrap();
    }
    let outside = f.state.join("outside.log");
    f.write(&outside, "keep", 40);
    std::os::unix::fs::symlink(&outside, dir.join("current")).unwrap();

    assert_eq!(f.sweep(&[]).logs_removed, 4);
    assert!(live.exists());
    assert!(!dir.join("acp-server-t3-old.log").exists());
    assert!(
        dir.join(format!("acp-server-t3-{}.log", MAX_LOGS - 1))
            .exists()
    );
    assert!(!dir.join(format!("acp-server-t3-{MAX_LOGS}.log")).exists());
    assert!(outside.exists() && dir.join("current").symlink_metadata().is_ok());
    drop(running);
    assert_eq!(f.sweep(&[]).logs_removed, 1, "its process ended");
    f.assert_shared_untouched();
}

/// A failed removal says what failed, never where or what was in it.
#[test]
fn messages_hold_no_paths_or_secrets() {
    let f = Fixture::new("secrets");
    f.conversation(&f.slot("t"), "c", 1, 30);
    f.write(
        &f.slot("t").join("acp_token.json"),
        "synthetic-slot-secret",
        1,
    );
    fs::create_dir(f.slot("t").join(".conn.lock")).unwrap();
    let error = remove_thread_slots(&f.state, "t").unwrap_err();
    assert!(
        !error.contains("synthetic") && !error.contains(f.state.to_str().unwrap()),
        "{error}"
    );
    let report = f.sweep(&[thread("t", RetentionState::Deleted, &["c"])]);
    assert_eq!((report.slots_removed, report.failed), (0, 1));
    assert!(!format!("{report:?}").contains("synthetic"));
    assert!(has(&f.slot("t"), "c"));
    f.assert_shared_untouched();
}
