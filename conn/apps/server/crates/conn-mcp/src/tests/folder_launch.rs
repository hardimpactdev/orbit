//! Launching a thread in an existing folder (Phase 2G-3), seen through the MCP tools: the
//! `existing_folder` launch option, the disabled switch, refused destinations, batch children,
//! and shared and isolated delegated children. Each test observes the provider's real
//! working directory: the fake provider records the policy of every session it opens, and
//! `write <file> <text>` writes into the turn's folder.

use std::{
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
};

use super::threads_handoff::{git, git_project};
use super::*;

const OFF: &str = "Launching a thread in an existing folder is turned off on this server.";
const NO_WORKTREE: &str = "A thread bound to its own folder cannot delegate into a new worktree.";

/// The one place that turns the switch on.
fn folder_launch_on(config: &mut conn_engine::EngineConfig) {
    config.folder_launch = true;
}

/// A fixture like `build_fixture`, with the switch set by [`folder_launch_on`] when `on`, and
/// the fake provider kept so a test can read what it opened.
struct Rig {
    f: Fixture,
    provider: Arc<FakeProvider>,
}

fn rig(name: &str, on: bool, host: Option<Arc<dyn conn_engine::EngineHost>>) -> Rig {
    let dir = std::env::temp_dir().join(format!(
        "conn-mcp-folder-launch-{name}-{}",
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
    config.host = host.or_else(|| Some(Arc::new(super::threads_handoff::FilesHost(files.clone()))));
    if on {
        folder_launch_on(&mut config);
    }
    let engine = Arc::new(SqliteEngine::open(config).unwrap());
    let panels = super::feature_ports::FakePanelsPort::default();
    let test_logins = super::feature_ports::FakeTestLoginsPort::default();
    let secrets = super::feature_ports::FakeSecretsPort::new(&dir, engine.clone());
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
        },
        provider,
    }
}

/// Counts every checkout the engine asks the host for, and makes none.
#[derive(Default)]
struct CountingHost {
    provisions: AtomicUsize,
}

impl conn_engine::EngineHost for CountingHost {
    fn provision_worktree(
        &self,
        _request: conn_engine::WorktreeRequest,
    ) -> conn_engine::BoxFuture<'_, Result<conn_engine::ProvisionedWorktree, String>> {
        self.provisions.fetch_add(1, Ordering::SeqCst);
        Box::pin(std::future::ready(Err(
            "this test makes no checkout".to_owned()
        )))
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

fn launch_args(folder: &str, key: &str, message: Option<&str>) -> Value {
    let mut args = json!({
        "projectId": project_id(), "title": "Folder", "clientRequestId": key,
        "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-5-5"},
        "runtimeMode": "auto",
        "workspaceStrategy": {"type": "existing_folder", "folderPath": folder},
    });
    if let Some(message) = message {
        args["message"] = json!(message);
    }
    args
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

async fn shell_list(f: &Fixture, key: &str) -> usize {
    let shell = f.service.config.engine.shell_snapshot().await.unwrap();
    conn_contract::to_json(&shell)[key]
        .as_array()
        .map_or(0, Vec::len)
}

async fn thread_count(f: &Fixture) -> usize {
    shell_list(f, "threads").await
}

async fn project_count(f: &Fixture) -> usize {
    shell_list(f, "projects").await
}

/// The file's text once the provider has written it.
async fn appears(path: &Path) -> String {
    for _ in 0..500 {
        if let Ok(body) = std::fs::read_to_string(path) {
            return body;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{} never appeared", path.display());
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

fn assert_all_cwd(opened: &[Value], folder: &str) {
    for policy in opened {
        assert_eq!(policy["cwd"], json!(folder), "{policy}");
    }
}

/// Launches a running parent bound to `folder` (the switch must be on).
async fn bound_parent(r: &Rig, folder: &str) -> String {
    let mut c = Client::open(&r.f.service, client(true)).await;
    let launched = c
        .ok(
            "conn_thread_launch",
            launch_args(folder, "parent", Some("hang")),
        )
        .await;
    let id = launched["threadId"].as_str().unwrap().to_owned();
    assert_eq!(thread_of(&r.f, &id).await["folderPath"], json!(folder));
    id
}

/// 1. A launch stores the canonical folder, runs the provider there, and a retry with the
/// same key makes no second thread or run.
#[tokio::test(flavor = "current_thread")]
async fn a_launch_binds_the_canonical_folder_and_runs_there() {
    let r = rig("launch", true, None);
    let f = &r.f;
    let x = make_folder(f, "bound-x");
    let xs = text(&x);
    let projects = project_count(f).await;
    let mut c = Client::open(&f.service, client(true)).await;

    // A trailing separator names the same folder; the stored path has none.
    let args = launch_args(&format!("{xs}/"), "bound", Some("write launch.txt first"));
    let launched = c.ok("conn_thread_launch", args.clone()).await;
    let id = launched["threadId"].as_str().unwrap().to_owned();
    let thread = thread_of(f, &id).await;
    assert_eq!(thread["folderPath"], json!(xs), "{thread}");
    assert!(thread["worktreePath"].is_null(), "{thread}");
    assert!(thread["branch"].is_null(), "{thread}");
    assert_eq!(thread["projectId"], project_id());
    assert_eq!(appears(&x.join("launch.txt")).await, "first\n");
    let opened = policies(&r.provider, 1).await;
    assert_eq!(opened.len(), 1);
    assert_all_cwd(&opened, &xs);
    assert!(!Path::new(ROOT).join("launch.txt").exists());

    // The same call again answers the same thread and starts nothing.
    let again = c.ok("conn_thread_launch", args).await;
    assert_eq!(again["threadId"], id.as_str());
    assert_eq!(thread_count(f).await, 1);
    assert_eq!(r.provider.sessions.load(Ordering::SeqCst), 1);

    // A symlink to the folder binds the folder it points to.
    let link = f.dir.join("link-x");
    std::os::unix::fs::symlink(&x, &link).unwrap();
    let via = c
        .ok(
            "conn_thread_launch",
            launch_args(&text(&link), "linked", Some("write link.txt second")),
        )
        .await;
    let via = via["threadId"].as_str().unwrap().to_owned();
    assert_eq!(thread_of(f, &via).await["folderPath"], json!(xs));
    assert_eq!(appears(&x.join("link.txt")).await, "second\n");
    assert_all_cwd(&policies(&r.provider, 2).await, &xs);
    assert_eq!(thread_count(f).await, 2);
    assert_eq!(project_count(f).await, projects);
}

/// 2. With the switch off the same call is refused, and nothing is made.
#[tokio::test(flavor = "current_thread")]
async fn a_launch_is_refused_while_the_switch_is_off() {
    let r = rig("off", false, None);
    let f = &r.f;
    let x = make_folder(f, "off-x");
    let projects = project_count(f).await;
    let mut c = Client::open(&f.service, client(true)).await;
    let (_, message) = c
        .failure(
            "conn_thread_launch",
            launch_args(&text(&x), "off", Some("write off.txt no")),
        )
        .await;
    assert!(message.contains(OFF), "{message}");
    assert_eq!(thread_count(f).await, 0);
    assert_eq!(project_count(f).await, projects);
    assert_eq!(r.provider.sessions.load(Ordering::SeqCst), 0);
    assert_eq!(entries(&x), ["keep.txt"]);
    assert!(!Path::new(ROOT).join("off.txt").exists());
}

/// 3. A missing target, a file and a relative path are refused; nothing is created.
#[tokio::test(flavor = "current_thread")]
async fn a_missing_or_unusable_target_is_refused_and_creates_nothing() {
    let r = rig("targets", true, None);
    let f = &r.f;
    let missing = f.dir.join("missing").join("deeper");
    let file = f.dir.join("a-file.txt");
    std::fs::write(&file, "data\n").unwrap();
    let mut c = Client::open(&f.service, client(true)).await;
    for (path, expected, key) in [
        (text(&missing), "does not exist", "missing"),
        (text(&file), "is not a directory", "file"),
        (
            "relative/folder".to_owned(),
            "must be an absolute path",
            "relative",
        ),
    ] {
        let (_, message) = c
            .failure(
                "conn_thread_launch",
                launch_args(&path, key, Some("write never.txt no")),
            )
            .await;
        assert!(message.contains(expected), "{path}: {message}");
        assert_eq!(thread_count(f).await, 0, "{path}");
    }
    assert!(!missing.exists());
    assert!(!f.dir.join("missing").exists());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "data\n");
    assert_eq!(r.provider.sessions.load(Ordering::SeqCst), 0);
}

/// 4. A bound parent's batch children bind the parent's folder and run in it; a retry makes
/// no more threads. With the switch off the batch is refused and makes none.
#[tokio::test(flavor = "current_thread")]
async fn batch_children_of_a_bound_parent_inherit_its_folder() {
    let r = rig("batch-on", true, None);
    let f = &r.f;
    let x = make_folder(f, "batch-x");
    let xs = text(&x);
    let parent = bound_parent(&r, &xs).await;
    let mut agent = Client::open(&f.service, parent_caller(&parent)).await;
    let input = json!({
        "threads": [{"prompt": "write one.txt a"}, {"prompt": "write two.txt b"}],
        "clientRequestId": "batch",
    });
    let batch = agent.ok("create_threads", input.clone()).await;
    let children = batch["threads"].as_array().unwrap().clone();
    assert_eq!(children.len(), 2);
    for child in &children {
        let thread = thread_of(f, child["threadId"].as_str().unwrap()).await;
        assert_eq!(thread["folderPath"], json!(xs), "{thread}");
        assert!(thread["worktreePath"].is_null(), "{thread}");
        assert!(thread["branch"].is_null(), "{thread}");
    }
    assert_eq!(appears(&x.join("one.txt")).await, "a\n");
    assert_eq!(appears(&x.join("two.txt")).await, "b\n");
    // The parent and both children opened a session, each in the folder.
    assert_all_cwd(&policies(&r.provider, 3).await, &xs);
    let retry = agent.ok("create_threads", input).await;
    assert_eq!(
        retry["threads"][0]["threadId"], children[0]["threadId"],
        "{retry}"
    );
    assert_eq!(thread_count(f).await, 3);

    // Off: a saved binding still resolves, but a new child is refused.
    let r = rig("batch-off", false, None);
    let f = &r.f;
    let x = make_folder(f, "batch-off-x");
    let mut swamp = Client::open(&f.service, client(true)).await;
    let plain = swamp
        .ok(
            "conn_thread_launch",
            json!({
                "projectId": project_id(), "title": "Parent", "message": "hang",
                "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-5-5"},
                "runtimeMode": "auto",
            }),
        )
        .await;
    let plain = plain["threadId"].as_str().unwrap().to_owned();
    f.sqlite
        .seed_thread_fields(&plain, json!({"folderPath": text(&x)}))
        .await
        .unwrap();
    let mut agent = Client::open(&f.service, parent_caller(&plain)).await;
    let (_, message) = agent
        .failure(
            "create_threads",
            json!({
                "threads": [{"prompt": "write one.txt a"}, {"prompt": "write two.txt b"}],
                "clientRequestId": "batch-off",
            }),
        )
        .await;
    assert!(message.contains(OFF), "{message}");
    assert_eq!(thread_count(f).await, 1);
    assert_eq!(entries(&x), ["keep.txt"]);
}

/// 5. A shared delegated child of a bound parent binds the same folder and runs in it.
#[tokio::test(flavor = "current_thread")]
async fn a_shared_child_inherits_the_parents_folder() {
    let r = rig("shared-child", true, None);
    let f = &r.f;
    let x = make_folder(f, "shared-x");
    let xs = text(&x);
    let parent = bound_parent(&r, &xs).await;
    let mut agent = Client::open(&f.service, parent_caller(&parent)).await;
    let task = agent
        .ok(
            "delegate_task",
            json!({"task": "child work", "isolation": "shared", "clientRequestId": "shared"}),
        )
        .await;
    let child = task["childThreadId"].as_str().unwrap().to_owned();
    let thread = thread_of(f, &child).await;
    assert_eq!(thread["folderPath"], json!(xs), "{thread}");
    assert!(thread["worktreePath"].is_null(), "{thread}");
    assert!(thread["branch"].is_null(), "{thread}");
    // The parent's session and the child's session both opened in the folder.
    assert_all_cwd(&policies(&r.provider, 2).await, &xs);
    assert_eq!(entries(&x), ["keep.txt"]);
}

/// 6. An isolated-worktree child of a bound parent is refused before any git work.
#[tokio::test(flavor = "current_thread")]
async fn an_isolated_child_of_a_bound_parent_is_refused() {
    let host = Arc::new(CountingHost::default());
    let r = rig(
        "isolated-child",
        true,
        Some(host.clone() as Arc<dyn conn_engine::EngineHost>),
    );
    let f = &r.f;
    let root = git_project(f).await;
    let x = make_folder(f, "isolated-x");
    let parent = bound_parent(&r, &text(&x)).await;
    let before = thread_count(f).await;
    let mut agent = Client::open(&f.service, parent_caller(&parent)).await;
    let (_, message) = agent
        .failure(
            "delegate_task",
            json!({"task": "child work", "isolation": "worktree", "clientRequestId": "iso"}),
        )
        .await;
    assert!(message.contains(NO_WORKTREE), "{message}");
    assert_eq!(thread_count(f).await, before);
    assert_eq!(host.provisions.load(Ordering::SeqCst), 0);
    let listed = git(&root, &["worktree", "list", "--porcelain"]);
    assert_eq!(listed.matches("worktree ").count(), 1, "{listed}");
    assert_eq!(git(&root, &["branch", "--format=%(refname:short)"]), "main");
    assert_eq!(entries(&x), ["keep.txt"]);
}

/// 7. A root launch and an `existing_worktree` launch stay as before, with the switch off or
/// on: no `folderPath`, and the provider runs in the project's checkout.
#[tokio::test(flavor = "current_thread")]
async fn root_and_worktree_launches_are_unchanged() {
    for on in [false, true] {
        let r = rig(&format!("controls-{on}"), on, None);
        let f = &r.f;
        let root = git_project(f).await;
        let rs = text(&root);
        let mut c = Client::open(&f.service, client(true)).await;
        let model = json!({"instanceId": "claudeAgent", "model": "claude-haiku-5-5"});
        let legacy = c
            .ok(
                "conn_thread_launch",
                json!({
                    "projectId": project_id(), "title": "Legacy", "clientRequestId": "legacy",
                    "modelSelection": model, "message": "write legacy.txt root",
                }),
            )
            .await;
        let thread = thread_of(f, legacy["threadId"].as_str().unwrap()).await;
        assert!(thread["folderPath"].is_null(), "{on}: {thread}");
        assert!(thread["worktreePath"].is_null(), "{on}: {thread}");
        assert_eq!(appears(&root.join("legacy.txt")).await, "root\n");

        let bound = c
            .ok(
                "conn_thread_launch",
                json!({
                    "projectId": project_id(), "title": "Worktree", "clientRequestId": "wt",
                    "modelSelection": model, "message": "write wt.txt wt",
                    "workspaceStrategy": {"type": "existing_worktree", "worktreePath": rs},
                }),
            )
            .await;
        let thread = thread_of(f, bound["threadId"].as_str().unwrap()).await;
        assert!(thread["folderPath"].is_null(), "{on}: {thread}");
        assert_eq!(thread["worktreePath"], json!(rs), "{on}: {thread}");
        assert_eq!(appears(&root.join("wt.txt")).await, "wt\n");
        assert_all_cwd(&policies(&r.provider, 2).await, &rs);
        assert_eq!(thread_count(f).await, 2);
    }
}

/// Conflicting choices are refused: a worktree, base or branch with the folder, and the
/// folder of another registered project. Nothing is made or registered.
#[tokio::test(flavor = "current_thread")]
async fn conflicting_choices_are_refused_and_make_nothing() {
    let r = rig("conflicts", true, None);
    let f = &r.f;
    let root = git_project(f).await;
    let x = make_folder(f, "conflict-x");
    let xs = text(&x);
    let other = f.dir.join("other-project");
    std::fs::create_dir_all(&other).unwrap();
    git(&other, &["init", "-q", "-b", "main"]);
    let mut c = Client::open(&f.service, client(true)).await;
    c.ok(
        "conn_project_create",
        json!({"title": "Other", "workspaceRoot": other}),
    )
    .await;
    let projects = project_count(f).await;
    let before = thread_count(f).await;
    let other_files = entries(&other);

    for (name, extra) in [
        ("worktreePath", json!(text(&root))),
        ("branch", json!("topic")),
        ("baseRef", json!("main")),
    ] {
        let mut args = launch_args(&xs, name, Some("write never.txt no"));
        args["workspaceStrategy"][name] = extra;
        let (_, message) = c.failure("conn_thread_launch", args).await;
        assert!(message.contains("cannot also name"), "{name}: {message}");
    }
    let (_, message) = c
        .failure(
            "conn_thread_launch",
            launch_args(&text(&other), "other", Some("write never.txt no")),
        )
        .await;
    assert!(message.contains("is the folder of project"), "{message}");

    assert_eq!(thread_count(f).await, before);
    assert_eq!(project_count(f).await, projects);
    assert_eq!(r.provider.sessions.load(Ordering::SeqCst), 0);
    assert_eq!(entries(&x), ["keep.txt"]);
    assert_eq!(entries(&other), other_files);
}

/// 9. A bound agent's own subagent launch (`conn_thread_launch` with a local `delegatedFrom`)
/// works in the parent's folder: with no strategy it inherits it, and any other strategy is
/// refused before a thread or checkout is made.
#[tokio::test(flavor = "current_thread")]
async fn a_subagent_launch_of_a_bound_parent_works_in_its_folder() {
    let host = Arc::new(CountingHost::default());
    let r = rig(
        "subagent-launch",
        true,
        Some(host.clone() as Arc<dyn conn_engine::EngineHost>),
    );
    let f = &r.f;
    let x = make_folder(f, "subagent-x");
    let xs = text(&x);
    let parent = bound_parent(&r, &xs).await;
    let from = json!({"environmentId": "env-test", "threadId": parent, "title": "Folder"});
    let mut agent = Client::open(&f.service, parent_caller(&parent)).await;
    let before = thread_count(f).await;
    for (key, strategy) in [
        ("sub-root", json!({"type": "root"})),
        ("sub-tree", json!({"type": "worktree", "baseRef": "main"})),
    ] {
        let mut args = launch_args(&xs, key, Some("child"));
        args["workspaceStrategy"] = strategy;
        args["delegatedFrom"] = from.clone();
        let (_, message) = agent.failure("conn_thread_launch", args).await;
        assert!(message.contains("works in that folder"), "{key}: {message}");
    }
    assert_eq!(
        thread_count(f).await,
        before,
        "no thread for a refused launch"
    );
    assert_eq!(host.provisions.load(Ordering::SeqCst), 0, "no checkout");

    let mut args = launch_args(&xs, "sub-inherit", Some("child"));
    args.as_object_mut().unwrap().remove("workspaceStrategy");
    args["delegatedFrom"] = from;
    let launched = agent.ok("conn_thread_launch", args).await;
    let child = launched["threadId"].as_str().unwrap().to_owned();
    let thread = thread_of(f, &child).await;
    assert_eq!(thread["folderPath"], json!(xs), "{thread}");
    assert!(thread["worktreePath"].is_null(), "{thread}");
    assert_all_cwd(&policies(&r.provider, 2).await, &xs);
}
