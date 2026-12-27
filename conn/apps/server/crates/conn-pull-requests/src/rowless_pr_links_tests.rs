//! Pull request links of threads bound to their own folder (`folderPath`, 7D-8b), with and
//! without a Conn Server project row.
//!
//! - Two bound folders with the same branch are two checkouts: each is looked up apart, and
//!   each write names its own folder.
//! - The repository and its credentials come from the thread's registered project only. A
//!   thread whose project has no row is never read through another project on the same host,
//!   and a bound folder in another repository is never looked up in the project's.
//! - A folder that moved, was swapped for a symlink or is not a checkout is not looked up, and
//!   the lookup never falls back to the project's checkout.
//! - Linked threads stay readable without a project row, live and archived.
//!
//! Every test name starts with `rowless_pr_links_`.

use super::*;

/// The project id no shell here has a row for.
const ROWLESS: &str = "project:rowless";

/// `rel` made as a Git checkout under `dir`, with `origin` at `remote` when one is given.
/// Returns its canonical path, as a bound thread stores it.
fn checkout(dir: &TestDir, rel: &str, remote: Option<&str>) -> String {
    let path = dir.0.join(rel);
    std::fs::create_dir_all(&path).expect("folder");
    let git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(&path)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .expect("git");
        assert!(status.success(), "git {args:?}");
    };
    git(&["init", "-q"]);
    if let Some(remote) = remote {
        git(&["config", "remote.origin.url", remote]);
    }
    canonical(&path)
}

fn canonical(path: &std::path::Path) -> String {
    std::fs::canonicalize(path)
        .expect("canonical")
        .to_str()
        .expect("utf-8")
        .to_owned()
}

fn bound_thread(id: &str, project: &str, branch: Option<&str>, folder: &str) -> Value {
    let mut thread = branch_thread(id, branch.unwrap_or_default());
    thread["projectId"] = json!(project);
    thread["branch"] = json!(branch);
    thread["folderPath"] = json!(folder);
    thread
}

fn link_seven() -> Value {
    json!({"host": "github.com", "repository": "a/b", "number": 7,
        "url": "https://github.com/a/b/pull/7", "source": "manual",
        "linkedAt": "2026-11-16T00:00:00.000Z", "snapshot": null, "stack": null})
}

fn dispatched(shell: &Shell) -> Vec<Value> {
    std::mem::take(&mut *shell.dispatched.lock().expect("dispatched"))
}

/// Two folders bound in the same project, with the same files and the same branch, and a
/// thread in the project's own checkout on that branch: three checkouts, three lookups. Each
/// branch write names the folder it read, and the unbound thread's names none.
#[tokio::test]
async fn rowless_pr_links_two_bound_folders_with_one_branch_are_looked_up_apart() {
    let dir = TestDir::new();
    let one = checkout(&dir, "one", Some("https://github.com/a/b.git"));
    let two = checkout(&dir, "two", Some("git@github.com:a/b.git"));
    for folder in [&one, &two] {
        std::fs::write(std::path::Path::new(folder).join("README.md"), "same").expect("file");
    }
    let shell = shell(&dir.0);
    let stub = HeadStub::new("a/b");
    let (base, task) = head_api(stub.clone()).await;
    shell.snapshot.lock().expect("snapshot")["threads"] = json!([
        bound_thread("t1", "p1", Some("feature"), &one),
        bound_thread("t2", "p1", Some("feature"), &two),
        branch_thread("third", "feature"),
    ]);
    let panel = panel(shell.clone(), &dir, &base);
    let mut links = links::Links::new(panel, links::Settles::default());
    links.tick().await;
    assert_eq!(
        *stub.asked.lock().expect("asked"),
        ["feature", "feature", "feature"],
        "one head per checkout"
    );
    let written = dispatched(&shell);
    let by_thread = |id: &str| {
        written
            .iter()
            .find(|c| c["threadId"] == id)
            .unwrap_or_else(|| panic!("a write for {id}: {written:?}"))
            .clone()
    };
    assert_eq!(written.len(), 3, "{written:?}");
    for (id, folder) in [
        ("t1", json!(one)),
        ("t2", json!(two)),
        ("third", Value::Null),
    ] {
        let command = by_thread(id);
        assert_eq!(command["type"], "thread.pull-request.sync");
        assert_eq!(command["projectId"], "p1");
        assert_eq!(command["branchPullRequest"]["number"], 7);
        assert_eq!(
            command["expected"]
                .get("folderPath")
                .cloned()
                .unwrap_or(Value::Null),
            folder,
            "{id}"
        );
        // The write decodes as the contract's command, folder included.
        let typed: Command = conn_contract::from_json(command.clone()).expect("contract");
        assert_eq!(
            conn_contract::to_json(&typed)["expected"],
            command["expected"]
        );
    }
    task.abort();
}

/// A thread whose project has no row here, bound to a checkout of the same repository a
/// registered project reads, is never read through that project: no link read, no branch
/// lookup, no write. The registered project's own thread on the same pull request is read.
#[tokio::test]
async fn rowless_pr_links_a_rowless_thread_borrows_no_project_repository() {
    let dir = TestDir::new();
    let folder = checkout(&dir, "rowless", Some("https://github.com/a/b.git"));
    let shell = shell(&dir.0);
    let stub = HeadStub::new("a/b");
    let (base, task) = head_api(stub.clone()).await;
    let mut rowless = bound_thread("r1", ROWLESS, Some("feature"), &folder);
    rowless["pullRequests"] = json!([link_seven()]);
    let mut own = branch_thread("t1", "unused");
    own["branch"] = Value::Null;
    own["pullRequests"] = json!([link_seven()]);
    shell.snapshot.lock().expect("snapshot")["threads"] = json!([rowless.clone(), own]);
    let panel = panel(shell.clone(), &dir, &base);
    let mut links = links::Links::new(panel, links::Settles::default());
    links.tick().await;
    assert_eq!(*stub.reads.lock().expect("reads"), ["PullRequestSummary"]);
    assert!(
        stub.asked.lock().expect("asked").is_empty(),
        "no branch lookup"
    );
    let written = dispatched(&shell);
    let [synced] = written.as_slice() else {
        panic!("one write: {written:?}")
    };
    assert_eq!(synced["type"], "thread.pull-request-link.sync");
    assert_eq!(synced["threadId"], "t1");

    // Its own events and a new link change nothing: it waits as a host that cannot be read.
    shell.snapshot.lock().expect("snapshot")["threads"] = json!([rowless.clone()]);
    links
        .handle(links::Request::Unsynced {
            project_id: ROWLESS.into(),
            link: link_seven(),
        })
        .await;
    links.handle(links::Request::Branch("r1".into())).await;
    assert_eq!(*stub.reads.lock().expect("reads"), ["PullRequestSummary"]);
    assert!(stub.asked.lock().expect("asked").is_empty());
    assert!(dispatched(&shell).is_empty());
    task.abort();
}

/// A thread bound in a registered project to a folder whose checkout is another repository,
/// or no checkout, is not looked up in the project's repository. Neither is a folder that
/// moved away or became a symlink to a checkout of the project's repository: the binding
/// names a directory that no longer holds, and the project's checkout never stands in. Each
/// keeps its saved pull request.
#[tokio::test]
async fn rowless_pr_links_unauthorized_or_retargeted_folders_are_not_looked_up() {
    let dir = TestDir::new();
    let other = checkout(&dir, "other", Some("https://github.com/x/y.git"));
    let no_remote = checkout(&dir, "no-remote", None);
    let plain = dir.0.join("plain");
    std::fs::create_dir_all(&plain).expect("plain");
    let plain = canonical(&plain);
    let gone = checkout(&dir, "gone", Some("https://github.com/a/b.git"));
    std::fs::remove_dir_all(&gone).expect("remove");
    let swapped = checkout(&dir, "swapped", Some("https://github.com/x/y.git"));
    let real = checkout(&dir, "real", Some("https://github.com/a/b.git"));
    std::fs::remove_dir_all(&swapped).expect("remove");
    std::os::unix::fs::symlink(&real, &swapped).expect("symlink");
    // The project's own checkout is a checkout of the project's repository: falling back to
    // it would find the pull request.
    let root = checkout(&dir, "root", Some("https://github.com/a/b.git"));
    let shell = shell(std::path::Path::new(&root));
    let stub = HeadStub::new("a/b");
    let (base, task) = head_api(stub.clone()).await;
    let saved = json!({"projectId": "p1", "repository": "a/b", "number": 9,
        "url": "https://github.com/a/b/pull/9"});
    let threads: Vec<Value> = [&other, &no_remote, &plain, &gone, &swapped]
        .iter()
        .enumerate()
        .map(|(n, folder)| {
            let mut thread = bound_thread(&format!("t{n}"), "p1", Some("feature"), folder);
            thread["branchPullRequest"] = saved.clone();
            thread
        })
        .collect();
    shell.snapshot.lock().expect("snapshot")["threads"] = json!(threads);
    let panel = panel(shell.clone(), &dir, &base);
    let mut links = links::Links::new(panel, links::Settles::default());
    links.tick().await;
    for n in 0..threads.len() {
        links.handle(links::Request::Branch(format!("t{n}"))).await;
    }
    assert!(stub.asked.lock().expect("asked").is_empty(), "no lookup");
    assert!(stub.reads.lock().expect("reads").is_empty(), "no read");
    assert!(
        dispatched(&shell).is_empty(),
        "the saved pull requests stay"
    );
    task.abort();
}

/// Linked threads are read from the thread records, not from project rows: bound threads of
/// a project with no row show, live and archived, and keep their settled state.
#[tokio::test]
async fn rowless_pr_links_linked_threads_read_rowless_records() {
    let dir = TestDir::new();
    let one = checkout(&dir, "one", Some("https://github.com/a/b.git"));
    let two = checkout(&dir, "two", Some("https://github.com/a/b.git"));
    let engine = shell(&dir.0);
    let mut live = bound_thread("live", ROWLESS, Some("feature"), &one);
    live["updatedAt"] = json!("2026-11-17T00:00:00.000Z");
    live["pullRequests"] = json!([link_seven()]);
    let mut archived = bound_thread("archived", ROWLESS, Some("feature"), &two);
    archived["archivedAt"] = json!("2026-11-16T12:00:00.000Z");
    archived["settledOverride"] = json!("settled");
    archived["pullRequests"] = json!([link_seven()]);
    engine.snapshot.lock().expect("snapshot")["threads"] = json!([live, archived]);
    let panel = panel(engine, &dir, "http://127.0.0.1:1");
    let mut table = MethodTable::new();
    register_panel(&mut table, panel);
    let mut input = reference();
    input["projectId"] = json!(ROWLESS);
    let result = call(&table, "pullRequests.linkedThreads", input)
        .await
        .expect("linked");
    let threads = result["threads"].as_array().expect("threads");
    let ids: Vec<&str> = threads.iter().map(|t| text(t, "id")).collect();
    assert_eq!(ids, ["live", "archived"], "{result}");
    assert_eq!(threads[1]["settled"], true);
}
