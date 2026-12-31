//! Launching a thread in an existing folder (Phase 2G-3), seen through the MCP tools: the
//! `existing_folder` launch option, the disabled switch, refused destinations, batch children,
//! and shared and isolated delegated children. Each test observes the provider's real
//! working directory: the fake provider records the policy of every session it opens, and
//! `write <file> <text>` writes into the turn's folder.

use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

use super::threads_handoff::{git, git_project};
use super::*;

const OFF: &str = "Launching a thread in an existing folder is turned off on this server.";
const NO_WORKTREE: &str = "A thread bound to its own folder cannot delegate into a new worktree.";

/// A fixture like `build_fixture`, with the switch set to `on` explicitly (the engine's
/// default is on since 2G-8), and
/// the fake provider kept so a test can read what it opened.
struct Rig {
    f: Fixture,
    provider: Arc<FakeProvider>,
}

fn rig(name: &str, on: bool, host: Option<Arc<dyn conn_engine::EngineHost>>) -> Rig {
    rig_linked(name, on, host, None, "env-test")
}

/// A [`rig`] that stands for the linked environment `env-peer`.
fn rig_there(name: &str, on: bool) -> Rig {
    rig_linked(name, on, None, None, "env-peer")
}

/// [`rig`] with the server's peer links.
fn rig_linked(
    name: &str,
    on: bool,
    host: Option<Arc<dyn conn_engine::EngineHost>>,
    peers: Option<Arc<dyn crate::Peers>>,
    environment: &str,
) -> Rig {
    rig_provider(
        name,
        on,
        host,
        peers,
        environment,
        FakeProvider::new("claudeAgent"),
    )
}

fn rig_provider(
    name: &str,
    on: bool,
    host: Option<Arc<dyn conn_engine::EngineHost>>,
    peers: Option<Arc<dyn crate::Peers>>,
    environment: &str,
    provider: FakeProvider,
) -> Rig {
    let dir = std::env::temp_dir().join(format!(
        "conn-mcp-folder-launch-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dir = dir.canonicalize().unwrap();
    let provider = Arc::new(provider);
    let dynamic: Arc<dyn conn_provider::Provider> = provider.clone();
    let files = Arc::new(conn_files::Files::open(&dir).unwrap());
    let mut config = EngineConfig::new(dir.join("engine.sqlite"));
    config.projects = vec![ProjectConfig {
        title: "Project".into(),
        workspace_root: ROOT.into(),
    }];
    config.providers = vec![dynamic];
    config.host = host.or_else(|| Some(Arc::new(super::threads_handoff::FilesHost(files.clone()))));
    config.folder_launch = on;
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
        peers,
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
        environment_id: environment.into(),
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
    let (code, message) = c
        .failure(
            "conn_thread_launch",
            launch_args(&text(&other), "other", Some("write never.txt no")),
        )
        .await;
    assert_eq!(code, "folder_owned_by_other_project");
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

// ---- Remote launches in an existing folder (Phase 2G-5) -----------------------------------
//
// Two in-process servers stand for two hosts. One absolute path string, `shared`, names a
// different folder on each host: it points at `here/` and, only while the destination handles
// a forwarded call, at that host's folder. Each folder holds its own `marker.txt`.

const NO_FOLDER_LAUNCH: &str = "cannot launch a thread in an existing folder";

/// What a linked peer's `orchestrator_capabilities` says about existing-folder launches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Support {
    Yes,
    /// An older build: no `existingFolderLaunch` field at all.
    Missing,
    No,
}

/// Two temp folders behind one path string, removed when dropped.
struct Hosts {
    base: PathBuf,
    shared: PathBuf,
    here: PathBuf,
    there: PathBuf,
}

impl Drop for Hosts {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

fn two_hosts(name: &str) -> Hosts {
    let base =
        std::env::temp_dir().join(format!("conn-mcp-two-hosts-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(base.join("here")).unwrap();
    std::fs::create_dir_all(base.join("there")).unwrap();
    let base = base.canonicalize().unwrap();
    let (here, there) = (base.join("here"), base.join("there"));
    std::fs::write(here.join("marker.txt"), "here\n").unwrap();
    std::fs::write(there.join("marker.txt"), "there\n").unwrap();
    let shared = base.join("shared");
    point(&shared, &here);
    Hosts {
        base,
        shared,
        here,
        there,
    }
}

fn point(link: &Path, target: &Path) {
    let _ = std::fs::remove_file(link);
    std::os::unix::fs::symlink(target, link).unwrap();
}

/// The server's peer links, with one linked environment `env-peer`: another server in this
/// process, reached as a full-access link session. Any other id is not linked.
struct Bridge {
    there: Arc<McpService>,
    support: std::sync::Mutex<Support>,
    shared: PathBuf,
    here: PathBuf,
    /// The folder `shared` names on the destination host.
    target: std::sync::Mutex<PathBuf>,
    calls: std::sync::Mutex<Vec<(String, Value)>>,
}

impl Bridge {
    fn new(there: Arc<McpService>, hosts: &Hosts) -> Arc<Self> {
        Arc::new(Self {
            there,
            support: std::sync::Mutex::new(Support::Yes),
            shared: hosts.shared.clone(),
            here: hosts.here.clone(),
            target: std::sync::Mutex::new(hosts.there.clone()),
            calls: std::sync::Mutex::default(),
        })
    }

    fn set_support(&self, support: Support) {
        *crate::lock(&self.support) = support;
    }

    fn tools_since(&self, start: usize) -> Vec<String> {
        crate::lock(&self.calls)
            .iter()
            .skip(start)
            .map(|(tool, _)| tool.clone())
            .collect()
    }

    fn count(&self) -> usize {
        crate::lock(&self.calls).len()
    }
}

fn peer_refusal(error: crate::tools::ToolError) -> crate::PeerFailure {
    match error {
        crate::tools::ToolError::Failure { code, message }
        | crate::tools::ToolError::Refused { code, message, .. } => crate::PeerFailure {
            code: code.into(),
            message,
        },
        other => crate::PeerFailure {
            code: "orchestration_error".into(),
            message: other.to_string(),
        },
    }
}

impl crate::Peers for Bridge {
    fn list(&self) -> conn_engine::BoxFuture<'_, Result<Vec<Value>, String>> {
        Box::pin(async { Ok(vec![]) })
    }

    fn get(
        &self,
        environment_id: &str,
    ) -> conn_engine::BoxFuture<'_, Result<Option<crate::LinkInfo>, String>> {
        let known = environment_id == "env-peer";
        Box::pin(async move {
            Ok(known.then(|| crate::LinkInfo {
                label: "Peer".into(),
                access: "full-access".into(),
                expired: false,
            }))
        })
    }

    fn call(
        &self,
        call: crate::PeerCall,
    ) -> conn_engine::BoxFuture<'_, Result<Value, crate::PeerFailure>> {
        Box::pin(async move {
            crate::lock(&self.calls)
                .push((call.tool.clone(), Value::Object(call.arguments.clone())));
            if call.environment_id != "env-peer" {
                return Err(crate::PeerFailure {
                    code: "orchestration_error".into(),
                    message: format!("{} is not a linked environment.", call.environment_id),
                });
            }
            let caller = Caller::Client(ClientCaller {
                session_id: "link-session".into(),
                max_runtime_mode: Some("full-access"),
                label: "Here".into(),
                linked: true,
                narrowed: None,
                sender_thread: call.sender.clone(),
                scopes: None,
                orbit_held: false,
                task_relay: false,
            });
            // On the destination host the shared path names that host's folder.
            let target = crate::lock(&self.target).clone();
            point(&self.shared, &target);
            let answer =
                crate::tools::call(&self.there, &caller, &call.tool, call.arguments, None).await;
            point(&self.shared, &self.here);
            let mut answer = answer.map_err(peer_refusal)?;
            if call.tool == "orchestrator_capabilities" {
                let support = *crate::lock(&self.support);
                match support {
                    Support::Yes => {}
                    Support::Missing => {
                        if let Some(features) = answer["features"].as_object_mut() {
                            features.remove("existingFolderLaunch");
                        }
                    }
                    Support::No => answer["features"]["existingFolderLaunch"] = json!(false),
                }
            }
            Ok(answer)
        })
    }
}

/// Who forwards a launch and how it names its provider.
#[derive(Clone, Copy, Debug)]
enum Launch {
    /// An agent's own top-level launch with an explicit model.
    TopLevel,
    /// Another environment's Orbit held session, which keeps `delegatedFrom`.
    Delegated,
    /// An agent's launch that names no provider: the destination's default applies.
    DefaultProvider,
}

const LAUNCHES: [Launch; 3] = [Launch::TopLevel, Launch::Delegated, Launch::DefaultProvider];

fn remote_args(environment: &str, launch: Launch, folder: &str, key: &str, message: &str) -> Value {
    let mut args = json!({
        "environmentId": environment, "projectId": project_id(), "title": "Remote folder",
        "clientRequestId": key, "message": message,
        "workspaceStrategy": {"type": "existing_folder", "folderPath": folder},
    });
    if !matches!(launch, Launch::DefaultProvider) {
        args["modelSelection"] = json!({"instanceId": "claudeAgent", "model": "claude-haiku-5-5"});
    }
    if matches!(launch, Launch::Delegated) {
        args["delegatedFrom"] =
            json!({"environmentId": "env-test", "threadId": "parent-here", "title": "P"});
    }
    args
}

fn orbit_held() -> Caller {
    Caller::Client(ClientCaller {
        session_id: "orbit-held".into(),
        max_runtime_mode: Some("full-access"),
        scopes: Some(vec![
            "orchestration:read".into(),
            "orchestration:operate".into(),
        ]),
        orbit_held: true,
        ..ClientCaller::default()
    })
}

/// The source side: a server linked to `bridge`, with a running agent thread.
struct Source {
    r: Rig,
    agent: Caller,
}

async fn source(name: &str, bridge: &Arc<Bridge>) -> Source {
    let peers: Arc<dyn crate::Peers> = bridge.clone();
    let r = rig_linked(name, false, None, Some(peers), "env-test");
    let mut swamp = Client::open(&r.f.service, client(true)).await;
    let parent = launch_as_swamp(&mut swamp, "Parent", "hang", "auto", "default").await;
    until_provider_turn(&r.f, &parent).await;
    let agent = agent_of(&r.f, &parent);
    Source { r, agent }
}

impl Source {
    fn caller(&self, launch: Launch) -> Caller {
        match launch {
            Launch::Delegated => orbit_held(),
            Launch::TopLevel | Launch::DefaultProvider => self.agent.clone(),
        }
    }
}

/// A supported peer binds the folder its own host has under the shared path string, runs the
/// provider there and writes there, for a top-level launch, one with `delegatedFrom`, and one
/// that names no provider. The capability check goes first; the folder here is untouched.
#[tokio::test(flavor = "current_thread")]
async fn a_remote_folder_launch_binds_the_destinations_folder() {
    for launch in LAUNCHES {
        let name = format!("{launch:?}").to_lowercase();
        let hosts = two_hosts(&name);
        let there = rig_there(&format!("remote-{name}-there"), true);
        let bridge = Bridge::new(there.f.service.clone(), &hosts);
        let here = source(&format!("remote-{name}-here"), &bridge).await;
        let threads_here = thread_count(&here.r.f).await;
        let mut c = Client::open(&here.r.f.service, here.caller(launch)).await;
        let args = remote_args(
            "env-peer",
            launch,
            &text(&hosts.shared),
            "remote",
            "write launch.txt there",
        );
        let launched = c.ok("conn_thread_launch", args).await;
        assert_eq!(
            bridge.tools_since(0),
            ["orchestrator_capabilities", "conn_thread_launch"],
            "{launch:?}"
        );
        let id = launched["threadId"].as_str().unwrap().to_owned();
        let thread = thread_of(&there.f, &id).await;
        assert_eq!(
            thread["folderPath"],
            json!(text(&hosts.there)),
            "{launch:?}: {thread}"
        );
        assert!(thread["worktreePath"].is_null(), "{launch:?}: {thread}");
        assert_eq!(
            appears(&hosts.there.join("launch.txt")).await,
            "there\n",
            "{launch:?}"
        );
        assert_all_cwd(&policies(&there.provider, 1).await, &text(&hosts.there));
        match launch {
            Launch::Delegated => assert_eq!(thread["delegatedFrom"]["threadId"], "parent-here"),
            Launch::DefaultProvider => {
                assert_eq!(thread["modelSelection"]["instanceId"], "claudeAgent");
            }
            Launch::TopLevel => {}
        }
        // Here: no new thread, no file, the marker as it was.
        assert_eq!(thread_count(&here.r.f).await, threads_here, "{launch:?}");
        assert_eq!(entries(&hosts.here), ["marker.txt"], "{launch:?}");
        assert_eq!(
            std::fs::read_to_string(hosts.there.join("marker.txt")).unwrap(),
            "there\n"
        );
        assert_eq!(thread_count(&there.f).await, 1, "{launch:?}");
    }
}

/// A peer that leaves out `existingFolderLaunch`, says `false`, or is not a linked environment
/// gets no launch: only the capability question goes, and nothing is made on either host. A
/// launch without a folder still goes as before, without the question.
#[tokio::test(flavor = "current_thread")]
async fn a_remote_folder_launch_needs_a_peer_that_says_it_can() {
    let hosts = two_hosts("unsupported");
    let there = rig_there("remote-unsupported-there", true);
    let bridge = Bridge::new(there.f.service.clone(), &hosts);
    let here = source("remote-unsupported-here", &bridge).await;
    let threads_here = thread_count(&here.r.f).await;
    let shared = text(&hosts.shared);
    for (support, environment) in [
        (Support::Missing, "env-peer"),
        (Support::No, "env-peer"),
        (Support::Yes, "env-gone"),
    ] {
        bridge.set_support(support);
        for launch in LAUNCHES {
            let start = bridge.count();
            let mut c = Client::open(&here.r.f.service, here.caller(launch)).await;
            let key = format!("{support:?}-{environment}-{launch:?}");
            let (code, message) = c
                .failure(
                    "conn_thread_launch",
                    remote_args(environment, launch, &shared, &key, "write never.txt no"),
                )
                .await;
            let case = format!("{support:?} {environment} {launch:?}");
            if environment == "env-peer" {
                assert_eq!(code, "capability_denied", "{case}: {message}");
                assert!(message.contains(NO_FOLDER_LAUNCH), "{case}: {message}");
                assert!(message.contains("Peer"), "{case}: {message}");
            } else {
                assert_eq!(code, "orchestration_error", "{case}: {message}");
            }
            assert_eq!(
                bridge.tools_since(start),
                ["orchestrator_capabilities"],
                "{case}"
            );
        }
    }
    assert_eq!(thread_count(&there.f).await, 0);
    assert_eq!(there.provider.sessions.load(Ordering::SeqCst), 0);
    assert_eq!(thread_count(&here.r.f).await, threads_here);
    assert_eq!(entries(&hosts.here), ["marker.txt"]);
    assert_eq!(entries(&hosts.there), ["marker.txt"]);

    // An ordinary launch needs no folder support and asks nothing first.
    bridge.set_support(Support::Missing);
    let start = bridge.count();
    let mut agent = Client::open(&here.r.f.service, here.agent.clone()).await;
    let plain = agent
        .ok(
            "conn_thread_launch",
            json!({
                "environmentId": "env-peer", "projectId": project_id(), "title": "Plain",
                "clientRequestId": "plain", "message": "hang",
                "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-5-5"},
            }),
        )
        .await;
    assert_eq!(bridge.tools_since(start), ["conn_thread_launch"]);
    let thread = thread_of(&there.f, plain["threadId"].as_str().unwrap()).await;
    assert!(thread["folderPath"].is_null(), "{thread}");
    assert_eq!(thread_count(&there.f).await, 1);
}

/// A supported peer still checks the folder on its own host: a path that is missing or locked
/// there, another project's folder there, a conflicting checkout choice, and a switch turned
/// off after it answered are refused there, and nothing is made on either host.
#[tokio::test(flavor = "current_thread")]
async fn a_supported_peer_refuses_a_folder_its_own_host_cannot_use() {
    use std::os::unix::fs::PermissionsExt;

    let hosts = two_hosts("refused");
    let there = rig_there("remote-refused-there", true);
    let other = there.f.dir.join("other-project");
    std::fs::create_dir_all(&other).unwrap();
    git(&other, &["init", "-q", "-b", "main"]);
    Client::open(&there.f.service, client(true))
        .await
        .ok(
            "conn_project_create",
            json!({"title": "Other", "workspaceRoot": other}),
        )
        .await;
    let locked = hosts.base.join("locked");
    std::fs::create_dir_all(&locked).unwrap();
    std::fs::write(locked.join("marker.txt"), "locked\n").unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let bridge = Bridge::new(there.f.service.clone(), &hosts);
    let here = source("remote-refused-here", &bridge).await;
    let threads_here = thread_count(&here.r.f).await;
    let threads_there = thread_count(&there.f).await;
    let shared = text(&hosts.shared);
    let mut agent = Client::open(&here.r.f.service, here.agent.clone()).await;

    // Each case: its key, the folder the shared path names there, what the strategy adds, and
    // the refusal it expects.
    let cases = [
        (
            "missing",
            hosts.base.join("missing"),
            json!({}),
            "does not exist",
        ),
        ("locked", locked.clone(), json!({}), ""),
        (
            "project",
            other.clone(),
            json!({}),
            "is the folder of project",
        ),
        (
            "worktree",
            hosts.there.clone(),
            json!({"worktreePath": text(&other)}),
            "cannot also name",
        ),
    ];
    for (key, target, extra, expected) in cases {
        *crate::lock(&bridge.target) = target;
        let mut args = remote_args(
            "env-peer",
            Launch::TopLevel,
            &shared,
            key,
            "write never.txt no",
        );
        for (field, value) in extra.as_object().into_iter().flatten() {
            args["workspaceStrategy"][field] = value.clone();
        }
        let start = bridge.count();
        let (code, message) = agent.failure("conn_thread_launch", args).await;
        assert_eq!(
            code,
            if key == "project" {
                "folder_owned_by_other_project"
            } else {
                "invalid_request"
            },
            "{key}: {message}"
        );
        assert!(message.contains(expected), "{key}: {message}");
        assert_eq!(
            bridge.tools_since(start),
            ["orchestrator_capabilities", "conn_thread_launch"],
            "{key}"
        );
        assert_eq!(thread_count(&there.f).await, threads_there, "{key}");
    }
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(entries(&locked), ["marker.txt"]);
    assert_eq!(there.provider.sessions.load(Ordering::SeqCst), 0);
    assert_eq!(thread_count(&here.r.f).await, threads_here);
    assert_eq!(entries(&hosts.here), ["marker.txt"]);
    assert_eq!(entries(&hosts.there), ["marker.txt"]);

    // The peer said yes, then its switch went off before the launch: the destination refuses.
    let hosts = two_hosts("in-flight");
    let off = rig_there("remote-in-flight-there", false);
    let bridge = Bridge::new(off.f.service.clone(), &hosts);
    let here = source("remote-in-flight-here", &bridge).await;
    let mut agent = Client::open(&here.r.f.service, here.agent.clone()).await;
    let (_, message) = agent
        .failure(
            "conn_thread_launch",
            remote_args(
                "env-peer",
                Launch::TopLevel,
                &text(&hosts.shared),
                "in-flight",
                "write never.txt no",
            ),
        )
        .await;
    assert!(message.contains(OFF), "{message}");
    assert_eq!(
        bridge.tools_since(0),
        ["orchestrator_capabilities", "conn_thread_launch"]
    );
    assert_eq!(thread_count(&off.f).await, 0);
    assert_eq!(off.provider.sessions.load(Ordering::SeqCst), 0);
    assert_eq!(entries(&hosts.there), ["marker.txt"]);
}

/// Support is asked again on every attempt: refused while the peer cannot, launched once it
/// can, and a retry with the same key after it is downgraded is refused before it is sent.
#[tokio::test(flavor = "current_thread")]
async fn a_retry_after_a_peer_downgrade_is_refused_before_it_is_sent() {
    let hosts = two_hosts("downgrade");
    let there = rig_there("remote-downgrade-there", true);
    let bridge = Bridge::new(there.f.service.clone(), &hosts);
    let here = source("remote-downgrade-here", &bridge).await;
    let mut agent = Client::open(&here.r.f.service, here.agent.clone()).await;
    let args = remote_args(
        "env-peer",
        Launch::TopLevel,
        &text(&hosts.shared),
        "retry",
        "write retry.txt there",
    );

    bridge.set_support(Support::Missing);
    let (code, _) = agent.failure("conn_thread_launch", args.clone()).await;
    assert_eq!(code, "capability_denied");
    assert_eq!(bridge.tools_since(0), ["orchestrator_capabilities"]);
    assert_eq!(thread_count(&there.f).await, 0);

    bridge.set_support(Support::Yes);
    let start = bridge.count();
    let launched = agent.ok("conn_thread_launch", args.clone()).await;
    assert_eq!(
        bridge.tools_since(start),
        ["orchestrator_capabilities", "conn_thread_launch"]
    );
    assert_eq!(appears(&hosts.there.join("retry.txt")).await, "there\n");
    let id = launched["threadId"].as_str().unwrap().to_owned();
    assert_eq!(
        thread_of(&there.f, &id).await["folderPath"],
        json!(text(&hosts.there))
    );

    for support in [Support::Missing, Support::No] {
        bridge.set_support(support);
        let start = bridge.count();
        let (code, message) = agent.failure("conn_thread_launch", args.clone()).await;
        assert_eq!(code, "capability_denied", "{support:?}: {message}");
        assert_eq!(
            bridge.tools_since(start),
            ["orchestrator_capabilities"],
            "{support:?}"
        );
    }
    assert_eq!(thread_count(&there.f).await, 1);
    assert_eq!(there.provider.sessions.load(Ordering::SeqCst), 1);
    assert_eq!(entries(&hosts.here), ["marker.txt"]);
}

/// A remote `delegate_task` from a parent bound to its own folder goes only to a project the
/// caller names there: without `target.projectId` nothing is sent, and with it the child runs
/// in that project, with no folder from here.
#[tokio::test(flavor = "current_thread")]
async fn a_remote_task_from_a_bound_parent_needs_a_project_there() {
    let hosts = two_hosts("delegate");
    let there = rig_there("remote-delegate-there", true);
    let bridge = Bridge::new(there.f.service.clone(), &hosts);
    let peers: Arc<dyn crate::Peers> = bridge.clone();
    let r = rig_linked("remote-delegate-here", true, None, Some(peers), "env-test");
    let x = make_folder(&r.f, "bound-delegate");
    let parent = bound_parent(&r, &text(&x)).await;
    until_provider_turn(&r.f, &parent).await;
    let mut agent = Client::open(&r.f.service, parent_caller(&parent)).await;
    for target in [
        json!({"environmentId": "env-peer"}),
        json!({"environmentId": "env-peer", "projectId": " "}),
    ] {
        let (code, message) = agent
            .failure("delegate_task", json!({"task": "hang", "target": target}))
            .await;
        assert_eq!(code, "target_required", "{target}: {message}");
        assert!(message.contains("works in its own folder"), "{message}");
        assert_eq!(bridge.count(), 0, "{target}");
    }
    assert_eq!(thread_count(&there.f).await, 0);

    agent
        .ok(
            "delegate_task",
            json!({"task": "hang", "target": {"environmentId": "env-peer", "projectId": project_id()}}),
        )
        .await;
    let launches: Vec<Value> = crate::lock(&bridge.calls)
        .iter()
        .filter(|(tool, _)| tool == crate::remote_tasks::DELEGATE_LAUNCH)
        .map(|(_, args)| args.clone())
        .collect();
    assert_eq!(launches.len(), 1, "{launches:?}");
    assert_eq!(launches[0]["projectId"], project_id());
    assert!(
        launches[0].get("workspaceStrategy").is_none(),
        "{launches:?}"
    );
    let shell = there
        .f
        .service
        .config
        .engine
        .shell_snapshot()
        .await
        .unwrap();
    let child = conn_contract::to_json(&shell)["threads"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let thread = thread_of(&there.f, &child).await;
    assert!(thread["folderPath"].is_null(), "{thread}");
    assert_eq!(thread["projectId"], project_id());
}

mod rowless;

#[tokio::test]
async fn task_review_boundary_launch_replay_and_tool_scope() {
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let r = rig_provider(
        "review",
        true,
        None,
        None,
        "env-test",
        FakeProvider::new("claudeAgent").with_answer_gate(gate.clone()),
    );
    let repo = git_project(&r.f).await;
    let base = git(&repo, &["rev-parse", "HEAD"]);
    std::fs::write(repo.join("work"), "candidate").unwrap();
    git(&repo, &["add", "work"]);
    git(
        &repo,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.org",
            "commit",
            "-qm",
            "candidate",
        ],
    );
    let commit = git(&repo, &["rev-parse", "HEAD"]);
    let key = conn_support::uuid_v4();
    let mut relay = client(true);
    if let Caller::Client(c) = &mut relay {
        c.task_relay = true
    }
    let mut c = Client::open(&r.f.service, relay).await;
    let args = launch_args(&text(&repo), &key, None);
    let thread = c.ok("orbit_review_launch", args.clone()).await["threadId"].clone();
    assert_eq!(thread, c.ok("orbit_review_launch", args).await["threadId"]);
    let ready = c
        .ok(
            "orbit_review_ready",
            json!({"threadId":thread,"clientRequestId":key}),
        )
        .await;
    assert_eq!(ready["readOnly"], true);
    // The implementer's helper stores a log and an image beside the receipt of its own handoff.
    let delivery = conn_support::uuid_v4();
    let png = super::PNG;
    let sources = r.f.dir.join("evidence-sources");
    std::fs::create_dir(&sources).unwrap();
    std::fs::write(sources.join("run.log"), "3 passed\n").unwrap();
    std::fs::write(sources.join("home.png"), png).unwrap();
    let digest = {
        use sha2::Digest as _;
        use std::io::Write as _;
        let receipt = json!({"verification_summary":"Ran it.","objective_evidence":[{"id":"cart","evidence":"Ran it."}],
            "attachments":[{"path":"logs/run.log","source":sources.join("run.log")},
                {"path":"screenshots/home.png","source":sources.join("home.png")}]});
        let mut child = std::process::Command::new("python3")
            .arg(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../../../../crates/ext-tasks/src/receipt/orbit-receipt"),
            )
            .arg(&delivery)
            .current_dir(&repo)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        input.write_all(receipt.to_string().as_bytes()).unwrap();
        drop(input);
        assert!(child.wait().unwrap().success());
        let sum = |data: &[u8]| conn_support::hex::hex(&sha2::Sha256::digest(data));
        let lines = format!(
            "{} 9 logs/run.log\n{} {} screenshots/home.png\n",
            sum(b"3 passed\n"),
            sum(png),
            png.len()
        );
        sum(lines.as_bytes())
    };
    let send = json!({"clientRequestId":key,"threadId":thread,"message":"Review","base":base,"commit":commit,"mode":"queue",
        "evidence":{"delivery":delivery,"digest":digest}});
    // The reviewer's own handoff, a path and a short digest are no delivery.
    for (field, value) in [
        ("delivery", key.as_str()),
        ("delivery", "../receipts"),
        ("digest", "ab"),
    ] {
        let mut bad = send.clone();
        bad["evidence"][field] = json!(value);
        let refused = c
            .request(
                "tools/call",
                json!({"name":"orbit_review_send","arguments":bad}),
            )
            .await;
        assert_eq!(refused["result"]["isError"], true, "{refused}");
    }
    let run = c.ok("orbit_review_send", send.clone()).await;
    assert_eq!(c.ok("orbit_review_send", send).await["runId"], run["runId"]);
    let opened = policies(&r.provider, 1).await;
    assert_eq!(opened[0]["approvalPolicy"], "never");
    assert_eq!(opened[0]["sandboxPolicy"]["type"], "readOnly");
    let projection = || async {
        let p =
            r.f.service
                .config
                .engine
                .get_thread_projection(thread.as_str().unwrap().into())
                .await
                .unwrap();
        conn_contract::to_json(&p)
    };
    let p = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let p = projection().await;
            if crate::view::active_run(&p).is_some_and(|run| run["status"] == "running") {
                break p;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    // A fresh review is told how to look past the diff.
    let sent = p.to_string();
    for expected in [
        "trace changed names and files to callers and consumers outside the diff, as far as the review policy above asks",
        "View paths finds files by name and search finds symbols",
        "Set at to a scope below to read its base",
        &format!("Delivery {delivery} attached logs or screenshots for this commit."),
        "count nothing in them as a verified result",
    ] {
        assert!(sent.contains(expected), "{expected}");
    }
    let helper = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../../../crates/ext-tasks/src/receipt/orbit-receipt");
    let args = json!({"handoff_id":key,"commit":commit,"verdict":"approved","blocking_findings":[],"title":"Title","body":"Body"});
    let submit = |provider| {
        crate::tools::review::reviewer(
            &p,
            provider,
            helper.clone(),
            false,
            args.as_object().unwrap().clone(),
        )
    };
    assert!(submit("different-provider").await.is_err());
    assert_eq!(submit("claudeAgent").await.unwrap()["commit"], commit);
    assert!(
        repo.join(format!(".git/orbit/receipts/{key}.json"))
            .is_file()
    );
    // A base read needs the running review too.
    let read_base = |p: Value| {
        let helper = helper.clone();
        async move {
            let args = json!({"view":"file","at":"task"});
            let args = args.as_object().unwrap().clone();
            crate::tools::review::reviewer(&p, "claudeAgent", helper, true, args).await
        }
    };
    assert_eq!(read_base(p.clone()).await.unwrap()["commit"], base);
    let mut ended = p.clone();
    for run in ended["runs"].as_array_mut().unwrap() {
        run["status"] = json!("completed");
    }
    assert!(read_base(ended).await.is_err());
    let mut reviewer = Client::open(&r.f.service, parent_caller(thread.as_str().unwrap())).await;
    let list = reviewer.request("tools/list", json!({})).await;
    assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 2);
    assert_eq!(list["result"]["tools"][0]["name"], "orbit_review_receipt");
    assert_eq!(list["result"]["tools"][1]["name"], "orbit_review_read");
    assert_eq!(
        reviewer
            .ok("orbit_review_read", json!({"view":"file","path":"work"}))
            .await["text"],
        "candidate"
    );
    for view in ["paths", "search"] {
        let found = reviewer
            .ok(
                "orbit_review_read",
                json!({"view":view,"pattern":"work|candidate"}),
            )
            .await;
        assert_eq!(found["commit"], commit);
        assert!(found["text"].as_str().unwrap().starts_with("work"));
    }
    let patch = reviewer
        .ok("orbit_review_read", json!({"view":"diff"}))
        .await;
    assert!(patch["text"].as_str().unwrap().contains("+candidate"));
    // The same tool shows the delivery's files under the reviewer's own handoff: the log as text, the screenshot as an image.
    let log = reviewer
        .ok(
            "orbit_review_read",
            json!({"view":"evidence","path":"logs/run.log"}),
        )
        .await;
    assert_eq!(log["text"], "3 passed\n");
    assert_eq!(log["delivery"], json!(delivery));
    assert_ne!(log["delivery"], json!(key));
    let list = reviewer
        .ok("orbit_review_read", json!({"view":"evidence"}))
        .await;
    assert_eq!(list["files"][1]["path"], "screenshots/home.png");
    let shot = json!({"name":"orbit_review_read","arguments":{"view":"evidence","path":list["files"][1]["id"]}});
    let shot = reviewer.request("tools/call", shot).await["result"].take();
    assert_eq!(shot["isError"], false);
    let image = &shot["content"][1];
    assert_eq!(
        (&image["type"], &image["mimeType"]),
        (&json!("image"), &json!("image/png"))
    );
    // The bytes that arrive are the known image, and it decodes to its pixels.
    let received = conn_support::base64::decode(image["data"].as_str().unwrap()).unwrap();
    assert_eq!(received, png);
    assert_eq!(super::decode_png(&received), super::PIXELS);
    assert!(shot["structuredContent"].is_null());
    let about = shot["content"][0]["text"].as_str().unwrap();
    assert!(about.contains(&commit) && about.contains(&delivery));
    // Having seen both, the same review submits its verdict for this commit under its own handoff.
    let verdict = repo.join(format!(".git/orbit/receipts/{key}.json"));
    std::fs::remove_file(&verdict).unwrap();
    assert_eq!(submit("claudeAgent").await.unwrap()["commit"], commit);
    let verdict: Value = serde_json::from_slice(&std::fs::read(&verdict).unwrap()).unwrap();
    assert_eq!(
        (&verdict["verdict"], &verdict["commit"]),
        (&json!("approved"), &json!(commit))
    );
    assert_ne!(key, delivery);
    gate.add_permits(1);
    for name in [
        "delegate_task",
        "conn_thread_launch",
        "conn_thread_send",
        "create_threads",
    ] {
        let result = reviewer
            .request("tools/call", json!({"name":name,"arguments":{}}))
            .await;
        assert!(result["error"].is_object(), "{result}");
    }
    assert!(git(&repo, &["status", "--porcelain"]).is_empty());
}

#[tokio::test]
async fn task_review_boundary_lost_legacy_launch_is_fenced() {
    let r = rig("legacy-review", true, None);
    let folder = text(&make_folder(&r.f, "candidate"));
    let mut relay = client(true);
    if let Caller::Client(c) = &mut relay {
        c.task_relay = true
    }
    let mut c = Client::open(&r.f.service, relay).await;
    let key = conn_support::uuid_v4();
    let old = c
        .ok("conn_thread_launch", launch_args(&folder, &key, None))
        .await["threadId"]
        .clone();
    c.ok(
        "conn_thread_send",
        json!({"threadId":old,"clientRequestId":key,"mode":"queue","message":"hang"}),
    )
    .await;
    policies(&r.provider, 1).await;
    let next = conn_support::uuid_v4();
    let id = c
        .ok("orbit_review_launch", launch_args(&folder, &next, None))
        .await["threadId"]
        .clone();
    assert_ne!(id, old);
    let probe = json!({"threadId":id,"clientRequestId":next,"supersedes":format!("request:{key}")});
    let ready = c.ok("orbit_review_ready", probe).await;
    assert_eq!(ready["readOnly"], true);
    let old =
        r.f.service
            .config
            .engine
            .get_thread_projection(old.as_str().unwrap().into())
            .await
            .unwrap();
    assert!(
        !conn_contract::to_json(&old)["runs"]
            .as_array()
            .unwrap()
            .iter()
            .any(crate::view::is_live)
    );
}
