//! The saved-server store's cross-process lock, editor authority while another process holds
//! it, and the bounded, parallel teardown of stdio servers.
//!
//! Another process holds the lock through `python3`'s `fcntl.flock`, the same `flock(2)` the
//! store takes.

#![cfg(unix)]
#![expect(
    clippy::expect_used,
    reason = "the helpers that start processes and threads panic as test assertions"
)]

use std::io::BufRead as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use conn_mcp_client::McpSessions;
use conn_mcp_client::bridge::{McpBridge, McpBridgeAction, McpBridgeReply};
use conn_mcp_client::servers::{McpServerDraft, McpTransport, new_mcp_server};
use conn_mcp_client::store::{
    McpServerStore, STORE_LOCK_BUSY, STORE_LOCK_CANCELLED, StoreLockWait, store_lock_path,
};
use serde_json::{Map, Value, json};

static SEQ: AtomicU64 = AtomicU64::new(0);

/// A fresh folder, canonical so that symlink checks compare like with like.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "conn-mcp-lock-{name}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("mkdir");
    std::fs::canonicalize(dir).expect("canonical")
}

/// Another process holding `flock(LOCK_EX)` on `path` until dropped.
struct Holder(Child);

impl Holder {
    fn lock(path: &Path) -> Self {
        let mut child = Command::new("python3")
            .args([
                "-c",
                "import fcntl, sys, time\n\
                 f = open(sys.argv[1], 'a')\n\
                 fcntl.flock(f, fcntl.LOCK_EX)\n\
                 print('locked', flush=True)\n\
                 time.sleep(3600)",
            ])
            .arg(path)
            .stdout(Stdio::piped())
            .spawn()
            .expect("python3");
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.take().expect("stdout"))
            .read_line(&mut line)
            .expect("read");
        assert_eq!(line.trim(), "locked", "the other process holds the lock");
        Self(child)
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn transact_file_locks_the_symlink_resolved_target_across_processes() {
    let dir = scratch("alias");
    std::fs::create_dir_all(dir.join("real")).expect("real");
    let direct = dir.join("real/mcp.json");
    McpServerStore::default()
        .write_to_file(&direct)
        .expect("store");
    let alias = dir.join("alias.json");
    std::os::unix::fs::symlink(&direct, &alias).expect("file alias");
    std::os::unix::fs::symlink(dir.join("real"), dir.join("linked")).expect("folder alias");
    let lock = dir.join("real/mcp.json.lock");
    for path in [&direct, &alias, &dir.join("linked/mcp.json")] {
        assert_eq!(store_lock_path(path).expect("lock path"), lock, "{path:?}");
    }

    let holder = Holder::lock(&lock);
    // A writer through the alias waits for the other process, then gives up, bounded.
    let started = Instant::now();
    let busy = McpServerStore::transact_file_with(
        &alias,
        "p",
        StoreLockWait {
            timeout: Duration::from_millis(300),
            cancelled: &|| false,
        },
        |store, key| {
            store.project_mut(key).add(new_mcp_server(None));
            Ok(())
        },
    );
    assert_eq!(busy.err().as_deref(), Some(STORE_LOCK_BUSY));
    assert!(started.elapsed() >= Duration::from_millis(300), "it waited");
    // A cancelled wait ends at once, long before its timeout.
    let started = Instant::now();
    let cancelled = McpServerStore::transact_file_with(
        &direct,
        "p",
        StoreLockWait {
            timeout: Duration::from_secs(30),
            cancelled: &|| true,
        },
        |_, _| Ok(()),
    );
    assert_eq!(cancelled.err().as_deref(), Some(STORE_LOCK_CANCELLED));
    assert!(started.elapsed() < Duration::from_secs(1), "not stalled");
    assert!(
        McpServerStore::load_from_file(&direct)
            .expect("store")
            .project("p")
            .is_none(),
        "nothing written"
    );
    drop(holder);
    let (store, ()) = McpServerStore::transact_file(&alias, "p", |store, key| {
        store.project_mut(key).add(new_mcp_server(None));
        Ok(())
    })
    .expect("free again");
    assert_eq!(store.project("p").map(|p| p.servers.len()), Some(1));
    assert!(
        std::fs::symlink_metadata(&alias)
            .expect("alias")
            .file_type()
            .is_symlink(),
        "the alias stays a symlink"
    );
    let _ = std::fs::remove_dir_all(dir);
}

fn editor(path: &Path) -> McpBridge {
    let (sessions, _events) = McpSessions::new();
    let read = path.to_path_buf();
    McpBridge::new(
        sessions,
        Arc::new(move || McpServerStore::load_from_file(&read).unwrap_or_default()),
    )
    .with_config_file(path.to_path_buf())
}

fn action(value: Value) -> McpBridgeAction {
    serde_json::from_value(value).expect("action")
}

/// Runs `action` on a thread of its own (it may wait for the file lock) and returns its reply.
fn dispatch_later(
    bridge: &McpBridge,
    action: McpBridgeAction,
) -> std::sync::mpsc::Receiver<McpBridgeReply> {
    let (tx, rx) = std::sync::mpsc::channel();
    let bridge = bridge.clone();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let _ = tx.send(runtime.block_on(bridge.dispatch(action)));
    });
    rx
}

#[test]
fn revocation_under_external_lock_contention_never_stalls_or_writes_stale_settings() {
    let dir = scratch("authority");
    let path = dir.join("mcp.json");
    let mut store = McpServerStore::default();
    let mut draft = new_mcp_server(None);
    draft.id = "a".into();
    draft.name = "Before".into();
    store.project_mut("local:p").add(draft);
    // A legacy entry under the raw key `q` for the assignment case.
    store.project_mut("q").add(new_mcp_server(None));
    store.write_to_file(&path).expect("store");
    let original = std::fs::read(&path).expect("bytes");
    let lock = store_lock_path(&path).expect("lock path");
    let edit = || {
        action(json!({
            "action": "configureServer", "ownerKey": "local:A", "projectKey": "local:p",
            "change": {"op": "edit", "serverId": "a", "name": "Stale"}
        }))
    };
    type Revoke = fn(&McpBridge);
    let revocations: [(&str, Revoke); 3] = [
        ("hidden", |bridge| bridge.set_config_visible(false)),
        ("no context", McpBridge::clear_config_context),
        ("context moved", |bridge| {
            bridge.set_config_context("local:A", Some("local:other"), None);
        }),
    ];
    for (why, revoke) in revocations {
        let bridge = editor(&path);
        bridge.set_config_context("local:A", Some("local:p"), None);
        bridge.set_config_visible(true);
        let holder = Holder::lock(&lock);
        let reply = dispatch_later(&bridge, edit());
        assert!(
            reply.recv_timeout(Duration::from_millis(300)).is_err(),
            "{why}: it waits for the other writer"
        );
        let started = Instant::now();
        revoke(&bridge);
        let reply = reply
            .recv_timeout(Duration::from_secs(1))
            .unwrap_or_else(|_| panic!("{why}: the revocation did not stall"));
        assert!(started.elapsed() < Duration::from_millis(500), "{why}");
        assert!(reply.error.is_some(), "{why}: {reply:?}");
        drop(holder);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(
            std::fs::read(&path).expect("bytes"),
            original,
            "{why}: no stale write"
        );
    }

    // A confirmed legacy assignment, waiting for the lock when the shell that saw the preview
    // goes away, assigns nothing.
    let bridge = editor(&path);
    bridge.set_config_context("local:A", Some("local:q"), None);
    let scope =
        json!({"action": "assignLegacyServers", "ownerKey": "local:A", "projectKey": "local:q"});
    let preview = dispatch_later(&bridge, action(scope.clone()))
        .recv_timeout(Duration::from_secs(5))
        .expect("preview");
    assert_eq!(preview.result["count"], json!(1), "{preview:?}");
    assert!(bridge.assignment_pending());
    let holder = Holder::lock(&lock);
    let mut confirm = scope;
    confirm["confirm"] = json!(true);
    let reply = dispatch_later(&bridge, action(confirm));
    assert!(
        reply.recv_timeout(Duration::from_millis(300)).is_err(),
        "waits"
    );
    bridge.clear_pending_assignment();
    let reply = reply
        .recv_timeout(Duration::from_secs(1))
        .expect("not stalled");
    assert!(reply.error.is_some(), "{reply:?}");
    drop(holder);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(
        std::fs::read(&path).expect("bytes"),
        original,
        "no stale assignment"
    );

    // With its authority intact, a waiting edit commits once the other writer lets go.
    let bridge = editor(&path);
    bridge.set_config_context("local:A", Some("local:p"), None);
    bridge.set_config_visible(true);
    let holder = Holder::lock(&lock);
    let reply = dispatch_later(&bridge, edit());
    std::thread::sleep(Duration::from_millis(200));
    drop(holder);
    let reply = reply.recv_timeout(Duration::from_secs(5)).expect("saved");
    assert_eq!(reply.error, None, "{reply:?}");
    let saved = McpServerStore::load_from_file(&path).expect("store");
    assert_eq!(
        saved.project("local:p").expect("p").servers[0].name,
        "Stale"
    );
    let _ = std::fs::remove_dir_all(dir);
}

fn process_alive(pid: i32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn pids(dir: &Path) -> Vec<i32> {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .filter_map(|entry| entry.file_name().to_string_lossy().parse().ok())
                .collect()
        })
        .unwrap_or_default()
}

fn stdio(id: &str, extra: &str) -> McpServerDraft {
    McpServerDraft {
        id: id.into(),
        name: id.to_uppercase(),
        transport: McpTransport::Stdio,
        command_line: format!(
            "python3 -u {}/tests/fixtures/teardown_mcp_server.py {extra}",
            env!("CARGO_MANIFEST_DIR")
        ),
        ..McpServerDraft::default()
    }
}

fn call(server: &str, text: String) -> McpBridgeAction {
    let mut arguments = Map::new();
    arguments.insert("text".into(), Value::String(text));
    McpBridgeAction::Call {
        project_key: "p".into(),
        server_id: server.into(),
        tool: "echo".into(),
        arguments,
        generation: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnect_all_stops_every_child_in_parallel_even_one_blocked_on_stdin() {
    let dir = scratch("teardown");
    let pid_dir = dir.join("pids");
    std::fs::create_dir_all(&pid_dir).expect("pids");
    let plain = format!("--pid-dir {}", pid_dir.display());
    let stubborn = format!("{plain} --stall --ignore-term");
    let mut store = McpServerStore::default();
    for draft in [
        stdio("a", &plain),
        stdio("b", &plain),
        stdio("c", &stubborn),
        stdio("d", &stubborn),
    ] {
        store.project_mut("p").add(draft);
    }
    let (sessions, mut events) = McpSessions::with_options(conn_mcp_client::McpOptions {
        environment: Some(std::env::vars().collect()),
        ..conn_mcp_client::McpOptions::default()
    });
    let bridge = McpBridge::new(sessions, Arc::new(move || store.clone()));
    let observe = bridge.event_observer();
    tokio::spawn(async move {
        while let Some(event) = events.recv().await {
            observe(&event);
        }
    });
    for id in ["a", "b", "c", "d"] {
        let reply = bridge
            .dispatch(McpBridgeAction::Connect {
                project_key: "p".into(),
                server_id: id.into(),
                workspace_root: None,
            })
            .await;
        assert_eq!(reply.error, None, "{id}: {reply:?}");
    }
    let started = pids(&pid_dir);
    assert_eq!(started.len(), 4, "four servers: {started:?}");
    // `c` and `d` stop reading at their first call; the second one, larger than the pipe,
    // blocks its writer on stdin.
    let mut waiting = Vec::new();
    for id in ["c", "d"] {
        for size in [1, 1 << 20] {
            let bridge = bridge.clone();
            waiting.push(tokio::spawn(async move {
                bridge.dispatch(call(id, "x".repeat(size))).await
            }));
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
    assert!(waiting.iter().all(|task| !task.is_finished()), "blocked");

    let begun = Instant::now();
    tokio::time::timeout(Duration::from_secs(12), bridge.disconnect_all())
        .await
        .expect("the teardown is bounded");
    let took = begun.elapsed();
    // Each stubborn server takes ~4 s (stdin closed, SIGTERM ignored, SIGKILL): together,
    // not one after the other.
    assert!(took < Duration::from_secs(7), "parallel: {took:?}");
    for pid in &started {
        assert!(!process_alive(*pid), "server {pid} is gone, reaped");
    }
    for task in waiting {
        let reply = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("blocked callers end")
            .expect("task");
        assert!(reply.error.is_some(), "{reply:?}");
    }
    let _ = std::fs::remove_dir_all(dir);
}
