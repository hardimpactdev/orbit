//! A bound agent's own subagent launch (`conn_thread_launch` with a local `delegatedFrom`)
//! inherits the parent's saved folder only while that folder still resolves to exactly itself
//! (Phase 2G-3, round 4). A saved path that became a symlink, or vanished, is refused before
//! any thread, run or folder is made. The helpers copy those of `folder_launch` on purpose.

use std::{path::Path, sync::atomic::Ordering};

use super::*;

/// A fixture with the folder-launch switch on, and the fake provider kept so a test can read
/// what it opened.
struct Rig {
    f: Fixture,
    provider: Arc<FakeProvider>,
}

fn rig(name: &str) -> Rig {
    let dir = std::env::temp_dir().join(format!(
        "conn-mcp-folder-children-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dir = dir.canonicalize().unwrap();
    let provider = Arc::new(FakeProvider::new("claudeAgent"));
    let dynamic: Arc<dyn conn_provider::Provider> = provider.clone();
    let files = Arc::new(conn_files::Files::open(&dir).unwrap());
    let mut config = EngineConfig::new(dir.join("engine.sqlite"));
    config.projects = vec![ProjectConfig {
        title: "Project".into(),
        workspace_root: ROOT.into(),
    }];
    config.providers = vec![dynamic];
    config.host = Some(Arc::new(super::threads_handoff::FilesHost(files.clone())));
    config.folder_launch = true;
    let engine = Arc::new(SqliteEngine::open(config).unwrap());
    let panels = super::feature_ports::FakePanelsPort::default();
    let test_logins = super::feature_ports::FakeTestLoginsPort::default();
    let secrets = super::feature_ports::FakeSecretsPort::new(&dir, engine.clone());
    let filings = crate::filings::fake::FakeFilings::with_projects(&[(84, "nick")]);
    let service = McpService::new(McpConfig {
        listen_address: "0.0.0.0:4711".parse().unwrap(),
        refresh_provider: None,
        files: Some(files),
        worktrees: Some(crate::WorktreeConfig {
            directory: Arc::new({
                let dir = dir.clone();
                move || dir.join("worktrees")
            }),
            settings: Arc::new(|| json!({})),
            terminals: None,
            hub: conn_vcs::VcsHub::default(),
        }),
        peers: None,
        settings: None,
        pull_requests: None,
        clone_repository: None,
        thread_filings: Some(Arc::new(filings.clone())),
        features: crate::Features {
            preview: Some(conn_preview::tabs::Preview::new(dir.clone())),
            panels: Some(Arc::new(panels.clone())),
            test_logins: Some(Arc::new(test_logins.clone())),
            secrets: Some(Arc::new(secrets.clone())),
            tool_results: Some(conn_provider::McpToolResults::default()),
            ..crate::Features::default()
        },
        engine: engine.clone(),
        environment_id: "env-test".into(),
        label: "Test".into(),
        server_version: "0.0.0".into(),
        platform: json!({"os": "linux", "arch": "x64"}),
        providers: {
            let listed = default_listing();
            Arc::new(move || listed.clone())
        },
    });
    Rig {
        f: Fixture {
            service,
            dir,
            keep_dir: false,
            panels: Some(panels),
            secrets: Some(secrets),
            test_logins: Some(test_logins),
            annotations: None,
            sqlite: engine,
            filings,
        },
        provider,
    }
}

/// A plain folder holding one file, outside every project.
fn make_folder(f: &Fixture, name: &str) -> PathBuf {
    let folder = f.dir.join(name);
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("keep.txt"), "keep\n").unwrap();
    folder
}

fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn text(path: &Path) -> String {
    path.to_str().unwrap().to_owned()
}

fn parent_caller(thread_id: &str) -> Caller {
    Caller::Thread(ThreadCaller {
        thread_id: thread_id.to_owned(),
        provider_session_id: "handoff-session".into(),
        provider_instance_id: "claudeAgent".into(),
        subagent: false,
        preview: true,
        device: false,
    })
}

async fn thread_of(f: &Fixture, id: &str) -> Value {
    f.service
        .config
        .engine
        .get_thread_projection(id.into())
        .await
        .map(|p| conn_contract::to_json(&p))
        .unwrap()["thread"]
        .clone()
}

async fn thread_count(f: &Fixture) -> usize {
    let shell = f.service.config.engine.shell_snapshot().await.unwrap();
    conn_contract::to_json(&shell)["threads"]
        .as_array()
        .map_or(0, Vec::len)
}

/// The policies of the provider's sessions once at least `count` have opened.
async fn policies(provider: &FakeProvider, count: usize) -> Vec<Value> {
    for _ in 0..500 {
        let opened = provider.opened_policies.lock().unwrap().clone();
        if opened.len() >= count {
            return opened;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("fewer than {count} provider sessions opened");
}

/// Launches a running parent bound to `folder`.
async fn bound_parent(r: &Rig, folder: &str) -> String {
    let mut c = Client::open(&r.f.service, client(true)).await;
    let launched = c
        .ok(
            "conn_thread_launch",
            json!({
                "projectId": project_id(), "title": "Folder", "clientRequestId": "parent",
                "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-5-5"},
                "runtimeMode": "auto", "message": "hang",
                "workspaceStrategy": {"type": "existing_folder", "folderPath": folder},
            }),
        )
        .await;
    let id = launched["threadId"].as_str().unwrap().to_owned();
    assert_eq!(thread_of(&r.f, &id).await["folderPath"], json!(folder));
    id
}

/// A subagent launch of `parent`: no strategy, or the folder named as `existing_folder`.
fn subagent_args(parent: &str, key: &str, folder: Option<&str>) -> Value {
    let mut args = json!({
        "projectId": project_id(), "title": "Child", "clientRequestId": key,
        "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-5-5"},
        "runtimeMode": "auto", "message": "child",
        "delegatedFrom": {"environmentId": "env-test", "threadId": parent, "title": "Folder"},
    });
    if let Some(folder) = folder {
        args["workspaceStrategy"] = json!({"type": "existing_folder", "folderPath": folder});
    }
    args
}

/// Moves `x` aside and puts a symlink to `y` at `x`'s path. Returns the moved folder.
fn replace_with_link(x: &Path, y: &Path) -> PathBuf {
    let moved = x.with_file_name("x-moved");
    std::fs::rename(x, &moved).unwrap();
    std::os::unix::fs::symlink(y, x).unwrap();
    moved
}

/// Runs a refused subagent launch of a parent whose folder `x` is now a link to `y`, and
/// checks that nothing was made.
async fn refused_through_link(name: &str, explicit: bool) {
    let r = rig(name);
    let f = &r.f;
    let x = make_folder(f, "parent-x");
    let y = make_folder(f, "other-y");
    let xs = text(&x);
    let parent = bound_parent(&r, &xs).await;
    // The parent's own session opens after its launch returns: count from there.
    policies(&r.provider, 1).await;
    let sessions = r.provider.sessions.load(Ordering::SeqCst);
    let before = thread_count(f).await;
    let moved = replace_with_link(&x, &y);

    let mut agent = Client::open(&f.service, parent_caller(&parent)).await;
    let args = subagent_args(&parent, "sub-link", explicit.then_some(xs.as_str()));
    let (code, message) = agent.failure("conn_thread_launch", args).await;
    assert_eq!(code, "invalid_request", "{message}");
    assert!(message.contains(&xs), "{message}");
    assert!(message.contains("another path"), "{message}");

    assert_eq!(
        thread_count(f).await,
        before,
        "no thread for a refused launch"
    );
    assert_eq!(
        r.provider.sessions.load(Ordering::SeqCst),
        sessions,
        "no provider session for a refused launch"
    );
    assert_eq!(entries(&y), ["keep.txt"], "the link's target is unchanged");
    assert_eq!(entries(&moved), ["keep.txt"]);
    assert_eq!(std::fs::read_link(&x).unwrap(), y);
    // The parent stays bound to the path it was launched in.
    assert_eq!(thread_of(f, &parent).await["folderPath"], json!(xs));
}

/// 1. The parent's folder `X` became a symlink to `Y`. A subagent launch with no strategy is
/// refused (it would have bound the child to `Y` while the parent stays bound to `X`). Fails
/// on head 8d440fc9: the launch succeeds and the child is bound to `Y`.
#[tokio::test(flavor = "current_thread")]
async fn an_inherited_launch_through_a_replaced_folder_is_refused() {
    refused_through_link("link-inherit", false).await;
}

/// 2. The same with `existing_folder` naming `X` explicitly. Fails on head 8d440fc9 for the
/// same reason.
#[tokio::test(flavor = "current_thread")]
async fn an_explicit_launch_through_a_replaced_folder_is_refused() {
    refused_through_link("link-explicit", true).await;
}

/// 3. The parent's folder was removed. Both forms are refused and the folder is not
/// recreated. Expected to pass on head 8d440fc9 too (the engine refuses a missing folder);
/// it guards the new check against recreating or accepting it.
#[tokio::test(flavor = "current_thread")]
async fn a_launch_after_the_folder_was_removed_is_refused() {
    let r = rig("removed");
    let f = &r.f;
    let x = make_folder(f, "removed-x");
    let xs = text(&x);
    let parent = bound_parent(&r, &xs).await;
    // The parent's own session opens after its launch returns: count from there.
    policies(&r.provider, 1).await;
    let sessions = r.provider.sessions.load(Ordering::SeqCst);
    let before = thread_count(f).await;
    std::fs::remove_dir_all(&x).unwrap();

    let mut agent = Client::open(&f.service, parent_caller(&parent)).await;
    for (key, folder) in [("gone-inherit", None), ("gone-explicit", Some(xs.as_str()))] {
        let (_, message) = agent
            .failure("conn_thread_launch", subagent_args(&parent, key, folder))
            .await;
        assert!(message.contains(&xs), "{key}: {message}");
    }
    assert_eq!(thread_count(f).await, before);
    assert_eq!(r.provider.sessions.load(Ordering::SeqCst), sessions);
    assert!(std::fs::symlink_metadata(&x).is_err(), "not recreated");
}

/// 4. Control: with the folder unchanged the subagent inherits it, binds it, and its provider
/// session runs there. Passes on head 8d440fc9 and after the fix.
#[tokio::test(flavor = "current_thread")]
async fn an_unchanged_folder_is_inherited_and_the_child_runs_in_it() {
    let r = rig("control");
    let f = &r.f;
    let x = make_folder(f, "control-x");
    let xs = text(&x);
    let parent = bound_parent(&r, &xs).await;
    let mut agent = Client::open(&f.service, parent_caller(&parent)).await;

    let launched = agent
        .ok("conn_thread_launch", subagent_args(&parent, "sub-ok", None))
        .await;
    let child = launched["threadId"].as_str().unwrap().to_owned();
    let thread = thread_of(f, &child).await;
    assert_eq!(thread["folderPath"], json!(xs), "{thread}");
    assert!(thread["worktreePath"].is_null(), "{thread}");

    // The explicit form naming the same folder works too.
    let explicit = agent
        .ok(
            "conn_thread_launch",
            subagent_args(&parent, "sub-ok-explicit", Some(&xs)),
        )
        .await;
    let second = thread_of(f, explicit["threadId"].as_str().unwrap()).await;
    assert_eq!(second["folderPath"], json!(xs), "{second}");

    let opened = policies(&r.provider, 3).await;
    for policy in &opened {
        assert_eq!(policy["cwd"], json!(xs), "{policy}");
    }
    assert_eq!(thread_count(f).await, 3);
    assert_eq!(entries(&x), ["keep.txt"]);
}
