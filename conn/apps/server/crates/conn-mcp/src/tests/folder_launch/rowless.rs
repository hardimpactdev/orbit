//! Threads bound to their own folder under a project id this server has no row for (7D-8c),
//! through the `/mcp` tools: list, search, launch, worktree status and list, delegation and
//! the launch setup script admit such a thread while it is live and its folder passes its
//! disk check. Unknown project ids, deleted and archived threads, gone or moved folders and
//! worktree moves stay refused, and no project row is made.

use super::*;

/// The project id the rowless threads name. No engine here registers it.
const ROWLESS: &str = "project:rowless";

fn rowless_args(folder: &str, key: &str, title: &str, message: Option<&str>) -> Value {
    let mut args = launch_args(folder, key, message);
    args["projectId"] = json!(ROWLESS);
    args["title"] = json!(title);
    args
}

/// Launches a thread bound to `folder` under [`ROWLESS`] from a client.
async fn rowless_thread(r: &Rig, folder: &str, key: &str, title: &str, hang: bool) -> String {
    let mut c = Client::open(&r.f.service, client(true)).await;
    let launched = c
        .ok(
            "conn_thread_launch",
            rowless_args(folder, key, title, hang.then_some("hang")),
        )
        .await;
    let id = launched["threadId"].as_str().unwrap().to_owned();
    let thread = thread_of(&r.f, &id).await;
    assert_eq!(thread["folderPath"], json!(folder), "{thread}");
    assert_eq!(thread["projectId"], json!(ROWLESS), "{thread}");
    id
}

async fn assert_no_project_made(f: &Fixture) {
    let shell = conn_contract::to_json(&f.service.config.engine.shell_snapshot().await.unwrap());
    let projects = shell["projects"].as_array().unwrap();
    assert_eq!(projects.len(), 1, "{projects:?}");
    assert!(projects.iter().all(|p| p["id"] != ROWLESS), "{projects:?}");
}

fn listed(result: &Value) -> Vec<String> {
    result["threads"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            t["threadId"]
                .as_str()
                .or(t["id"].as_str())
                .unwrap()
                .to_owned()
        })
        .collect()
}

fn found(result: &Value) -> Vec<String> {
    result["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["threadId"].as_str().unwrap().to_owned())
        .collect()
}

const NOT_FOUND: (&str, &str) = ("invalid_request", "The project was not found.");

#[tokio::test(flavor = "current_thread")]
async fn rowless_bound_threads_are_listed_and_searched_while_their_folder_holds() {
    let r = rig("rowless-list", true, None);
    let f = &r.f;
    let x = make_folder(f, "rowless-x");
    let xs = text(&x);
    let id = rowless_thread(&r, &xs, "list", "Quokka sentinel", false).await;
    let mut c = Client::open(&f.service, client(true)).await;

    let list = c
        .ok("conn_thread_list", json!({"projectId": ROWLESS}))
        .await;
    assert_eq!(listed(&list), std::slice::from_ref(&id), "{list}");
    let search = c.ok("conn_thread_search", json!({"query": "quokka"})).await;
    assert_eq!(found(&search), std::slice::from_ref(&id), "{search}");
    let search = c
        .ok(
            "conn_thread_search",
            json!({"query": "quokka", "projectId": ROWLESS}),
        )
        .await;
    assert_eq!(found(&search), std::slice::from_ref(&id), "{search}");
    // The thread itself lists its own project with no arguments.
    let mut agent = Client::open(&f.service, parent_caller(&id)).await;
    let own = agent.ok("conn_thread_list", json!({})).await;
    assert_eq!(listed(&own), std::slice::from_ref(&id), "{own}");

    // An id only a caller names stays unknown.
    let (code, message) = c
        .failure("conn_thread_list", json!({"projectId": "project:unknown"}))
        .await;
    assert_eq!((code.as_str(), message.as_str()), NOT_FOUND);

    // A gone folder admits nothing; restored at the same path, it admits again.
    let away = f.dir.join("rowless-x-away");
    std::fs::rename(&x, &away).unwrap();
    let (code, message) = c
        .failure("conn_thread_list", json!({"projectId": ROWLESS}))
        .await;
    assert_eq!((code.as_str(), message.as_str()), NOT_FOUND);
    let search = c.ok("conn_thread_search", json!({"query": "quokka"})).await;
    assert!(found(&search).is_empty(), "{search}");
    // A link in its place is a moved folder, not the bound one.
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&away, &x).unwrap();
        let (code, message) = c
            .failure("conn_thread_list", json!({"projectId": ROWLESS}))
            .await;
        assert_eq!((code.as_str(), message.as_str()), NOT_FOUND);
        std::fs::remove_file(&x).unwrap();
    }
    std::fs::rename(&away, &x).unwrap();
    let list = c
        .ok("conn_thread_list", json!({"projectId": ROWLESS}))
        .await;
    assert_eq!(listed(&list), std::slice::from_ref(&id), "{list}");

    // A deleted thread admits nothing.
    super::super::dispatch(
        f,
        json!({"type": "thread.delete", "commandId": "del-rowless", "threadId": id}),
    )
    .await;
    let (code, message) = c
        .failure("conn_thread_list", json!({"projectId": ROWLESS}))
        .await;
    assert_eq!((code.as_str(), message.as_str()), NOT_FOUND);
    let search = c.ok("conn_thread_search", json!({"query": "quokka"})).await;
    assert!(found(&search).is_empty(), "{search}");
    assert_no_project_made(f).await;
    assert_eq!(entries(&x), ["keep.txt"]);
}

#[tokio::test(flavor = "current_thread")]
async fn an_archived_rowless_thread_admits_nothing() {
    let r = rig("rowless-archived", true, None);
    let f = &r.f;
    let x = make_folder(f, "rowless-archived");
    let id = rowless_thread(&r, &text(&x), "archived", "Wombat sentinel", false).await;
    super::super::dispatch(
        f,
        json!({"type": "thread.archive", "commandId": "archive-rowless", "threadId": id}),
    )
    .await;
    let mut c = Client::open(&f.service, client(true)).await;
    let (code, message) = c
        .failure("conn_thread_list", json!({"projectId": ROWLESS}))
        .await;
    assert_eq!((code.as_str(), message.as_str()), NOT_FOUND);
    let search = c.ok("conn_thread_search", json!({"query": "wombat"})).await;
    assert!(found(&search).is_empty(), "{search}");
}

#[tokio::test(flavor = "current_thread")]
async fn rowless_worktree_tools_read_the_verified_folder_and_never_move_it() {
    let r = rig("rowless-worktree", true, None);
    let f = &r.f;
    let x = make_folder(f, "rowless-wt");
    let xs = text(&x);
    let id = rowless_thread(&r, &xs, "worktree", "Rowless worktree", true).await;
    until_provider_turn(f, &id).await;
    let mut agent = Client::open(&f.service, parent_caller(&id)).await;

    let status = agent.ok("conn_worktree_status", json!({})).await;
    assert_eq!(status["attached"], json!(false), "{status}");
    assert_eq!(status["worktreePath"], Value::Null, "{status}");
    assert_eq!(status["projectWorkspaceRoot"], json!(xs), "{status}");
    assert_eq!(status["folderPath"], json!(xs), "{status}");
    assert!(status["defaultStartFromOrigin"].is_boolean(), "{status}");

    // Refs come from the folder itself: a plain folder is no repository.
    let refs = agent.ok("conn_worktree_list", json!({})).await;
    assert_eq!(refs["isRepo"], json!(false), "{refs}");
    assert_eq!(refs["refs"], json!([]), "{refs}");

    // A bound thread never moves to a managed worktree, and nothing is made.
    let (code, message) = agent
        .failure(
            "conn_worktree_handoff",
            json!({"branch": "feature/rowless"}),
        )
        .await;
    assert_eq!(code, "invalid_request", "{message}");
    assert!(message.contains("bound to its own folder"), "{message}");
    assert!(!f.dir.join("worktrees").exists());
    assert!(thread_of(f, &id).await["worktreePath"].is_null());

    // A gone folder refuses each read with its own error.
    let away = f.dir.join("rowless-wt-away");
    std::fs::rename(&x, &away).unwrap();
    for tool in ["conn_worktree_status", "conn_worktree_list"] {
        let (code, message) = agent.failure(tool, json!({})).await;
        assert_eq!(code, "invalid_request", "{tool}: {message}");
        assert!(message.contains("no longer exists"), "{tool}: {message}");
    }
    assert!(!x.exists());
    assert_no_project_made(f).await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_rowless_bound_thread_launches_and_delegates_in_its_folder_only() {
    let r = rig("rowless-launch", true, None);
    let f = &r.f;
    let x = make_folder(f, "rowless-launch");
    let xs = text(&x);
    let parent = rowless_thread(&r, &xs, "parent", "Rowless parent", true).await;
    until_provider_turn(f, &parent).await;
    let mut agent = Client::open(&f.service, parent_caller(&parent)).await;

    // A sibling in the same folder, in the caller's project, with no row.
    let mut sibling = launch_args(&xs, "sibling", None);
    sibling
        .as_object_mut()
        .unwrap()
        .remove("projectId")
        .unwrap();
    let launched = agent.ok("conn_thread_launch", sibling).await;
    assert_eq!(launched["projectId"], json!(ROWLESS), "{launched}");
    let child = launched["threadId"].as_str().unwrap();
    assert_eq!(thread_of(f, child).await["folderPath"], json!(xs));

    // A reused worktree needs a project checkout; a root launch needs a project row.
    let mut reuse = launch_args(&xs, "reuse", None);
    reuse["projectId"] = json!(ROWLESS);
    reuse["workspaceStrategy"] = json!({"type": "existing_worktree", "worktreePath": xs});
    let (code, message) = agent.failure("conn_thread_launch", reuse).await;
    assert_eq!(code, "invalid_request", "{message}");
    assert!(
        message.contains("has no checkout on this server"),
        "{message}"
    );
    let mut root = launch_args(&xs, "root", None);
    root["projectId"] = json!(ROWLESS);
    root.as_object_mut().unwrap().remove("workspaceStrategy");
    let (_, message) = agent.failure("conn_thread_launch", root).await;
    assert!(
        message.contains(&format!("Project {ROWLESS} was not found")),
        "{message}"
    );
    // An unknown project with a reused worktree stays plainly unknown.
    let mut unknown = launch_args(&xs, "unknown", None);
    unknown["projectId"] = json!("project:unknown");
    unknown["workspaceStrategy"] = json!({"type": "existing_worktree", "worktreePath": xs});
    let (code, message) = agent.failure("conn_thread_launch", unknown).await;
    assert_eq!((code.as_str(), message.as_str()), NOT_FOUND);
    let threads = thread_count(f).await;

    // A shared child works in the parent's folder; isolation and another project stay refused.
    let task = agent
        .ok(
            "delegate_task",
            json!({"task": "child work", "isolation": "shared", "clientRequestId": "shared"}),
        )
        .await;
    let delegated = task["childThreadId"].as_str().unwrap().to_owned();
    let thread = thread_of(f, &delegated).await;
    assert_eq!(thread["folderPath"], json!(xs), "{thread}");
    assert_eq!(thread["projectId"], json!(ROWLESS), "{thread}");
    let (_, message) = agent
        .failure(
            "delegate_task",
            json!({"task": "child work", "isolation": "worktree", "clientRequestId": "iso"}),
        )
        .await;
    assert!(message.contains(NO_WORKTREE), "{message}");
    let (code, message) = agent
        .failure(
            "delegate_task",
            json!({"task": "child work", "target": {"projectId": project_id()}, "clientRequestId": "other"}),
        )
        .await;
    assert_eq!(code, "invalid_request", "{message}");
    assert!(
        message.contains("runs in this thread's project"),
        "{message}"
    );
    assert_eq!(thread_count(f).await, threads + 1);

    // A gone folder refuses a new launch there and makes nothing.
    let away = f.dir.join("rowless-launch-away");
    std::fs::rename(&x, &away).unwrap();
    let (_, message) = agent
        .failure(
            "conn_thread_launch",
            rowless_args(&xs, "gone", "Gone", None),
        )
        .await;
    assert!(message.contains("does not exist"), "{message}");
    let (_, message) = agent
        .failure(
            "delegate_task",
            json!({"task": "child work", "isolation": "shared", "clientRequestId": "gone"}),
        )
        .await;
    assert!(message.contains("no longer exists"), "{message}");
    assert!(!x.exists());
    assert_eq!(thread_count(f).await, threads + 1);
    assert_no_project_made(f).await;
    std::fs::rename(&away, &x).unwrap();
    assert_eq!(entries(&x), ["keep.txt"]);
}

/// A launch's setup script for a project with no row is skipped, as the settle lookup skips
/// it: Conn makes up no script and fails no launch.
#[tokio::test(flavor = "current_thread")]
async fn a_launch_setup_for_a_rowless_project_runs_no_script() {
    let r = rig("rowless-setup", true, None);
    let f = &r.f;
    let x = make_folder(f, "rowless-setup");
    for project in [ROWLESS, "project:unknown"] {
        let setup = f
            .service
            .start_launch_setup("thread:any", project, None, &text(&x), Box::new(|_| {}))
            .await;
        assert!(matches!(setup, Ok(None)), "{project}: {setup:?}");
    }
    assert_eq!(entries(&x), ["keep.txt"]);
    assert_no_project_made(f).await;
}
