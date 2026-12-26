//! Refuses a ref switch in a checkout while a thread works in it (upstream `sharedCheckoutGuard.ts`):
//! switching a shared checkout's ref moves every thread working in it, mid-turn included.

use std::{collections::HashSet, path::Path, sync::Arc};

use conn_contract::{GitCommandError, VcsPullError, lit};
use conn_engine::{Engine, WorkingThread};

use crate::table::Failure;

/// The checkout a ref switch would move: the `cwd` it runs in and the repository root git
/// names for it (`None` outside a repository, or when git cannot tell).
struct Checkout {
    cwd: String,
    root: Option<String>,
}

impl Checkout {
    /// Both spellings a stored worktree path may hold.
    fn paths(&self) -> Vec<&str> {
        let mut paths = vec![self.cwd.as_str()];
        if let Some(root) = self.root.as_deref().filter(|root| *root != self.cwd) {
            paths.push(root);
        }
        paths
    }

    /// Whether `path` is the checkout's root or lies under it, by its spelling alone.
    fn holds_lexically(&self, path: &str) -> bool {
        let base = self.root.as_deref().unwrap_or(&self.cwd);
        let path = Path::new(path);
        path.starts_with(base) || path.starts_with(&self.cwd)
    }
}

/// Where a working thread works, for the guard.
enum Workplace<'a> {
    /// Its bound folder, with that folder's own repository root when the folder passed its
    /// disk check ([`conn_engine::directory::verify_folder`]): `Verified(None)` is a folder
    /// git puts in no repository.
    Folder {
        path: &'a str,
        verified: Option<Option<String>>,
    },
    /// Its managed worktree.
    Worktree(&'a str),
    /// Its project's own checkout.
    Project(&'a str),
}

/// Whether a thread working in `place` works in `checkout`.
///
/// A bound folder shares the checkout when git names the same repository root for it, as a
/// monorepo package does; a folder in an independent worktree, or in its own repository nested
/// in the checkout, has another root. When the folder fails its disk check (gone, moved,
/// replaced by a link) or git cannot place it, its stored path decides by its spelling, so an
/// unreadable folder never lets a switch through under a thread that may still work there.
fn works_in(place: &Workplace<'_>, checkout: &Checkout, project_ids: &HashSet<String>) -> bool {
    match place {
        Workplace::Folder {
            verified: Some(Some(folder_root)),
            ..
        } => checkout.root.as_deref() == Some(folder_root.as_str()),
        Workplace::Folder { path, .. } => !path.is_empty() && checkout.holds_lexically(path),
        Workplace::Worktree(path) => checkout.paths().contains(path),
        Workplace::Project(project_id) => project_ids.contains(*project_id),
    }
}

/// Where `thread` works: a bound folder is checked on disk and placed by git.
async fn workplace(thread: &WorkingThread) -> Workplace<'_> {
    if let Some(path) = &thread.folder_path {
        let verified = if path.is_empty() {
            None
        } else if conn_engine::directory::verify_folder_async(path.clone())
            .await
            .is_ok()
        {
            match conn_vcs::repo::toplevel(Path::new(path)).await {
                Ok(root) => Some(root.map(|root| root.to_string_lossy().into_owned())),
                Err(_) => None,
            }
        } else {
            None
        };
        return Workplace::Folder { path, verified };
    }
    match &thread.worktree_path {
        Some(path) => Workplace::Worktree(path),
        None => Workplace::Project(&thread.project_id),
    }
}

/// Threads with an active run that work in `checkout`. A bound thread is matched by its
/// folder alone, never by its project id: it works in that folder with or without a project
/// row, and never in its project's root.
async fn busy_threads<'a>(
    checkout: &Checkout,
    project_ids: &HashSet<String>,
    threads: &'a [WorkingThread],
) -> Vec<&'a WorkingThread> {
    let mut busy = Vec::new();
    for thread in threads {
        if works_in(&workplace(thread).await, checkout, project_ids) {
            busy.push(thread);
        }
    }
    busy
}

fn describe_busy_checkout(titles: &[&str]) -> String {
    let quoted: Vec<String> = titles.iter().map(|title| format!("'{title}'")).collect();
    let names = match quoted.as_slice() {
        [first, second, rest @ ..] if !rest.is_empty() => {
            format!("{first}, {second} and {} more", rest.len())
        }
        _ => quoted.join(" and "),
    };
    let (verb, pronoun) = if quoted.len() == 1 {
        ("is", "it")
    } else {
        ("are", "them")
    };
    format!(
        "{names} {verb} still working in this checkout. Wait for {pronoun} to finish, or use a worktree for a separate branch."
    )
}

async fn repository_root(cwd: &str) -> Option<String> {
    conn_vcs::repo::toplevel(Path::new(cwd))
        .await
        .ok()
        .flatten()
        .map(|root| root.to_string_lossy().into_owned())
}

/// Fails with a `GitCommandError` naming the threads that work in `cwd`'s checkout. The store
/// and project lookups fail open, so a store or git hiccup never blocks a switch; a bound
/// folder that fails its own check is still matched by its stored path ([`works_in`]).
pub(super) async fn assert_checkout_idle(
    engine: Option<&Arc<dyn Engine>>,
    operation: &str,
    cwd: &str,
) -> Result<(), Failure> {
    let Some(engine) = engine else {
        return Ok(());
    };
    // `git checkout` from a subdirectory moves the whole checkout; records may hold either
    // spelling.
    let checkout = Checkout {
        cwd: cwd.to_owned(),
        root: repository_root(cwd).await,
    };
    let projects = engine.projects_snapshot().await.unwrap_or_default();
    let mut project_ids = HashSet::new();
    for project in &projects {
        let (Some(id), Some(workspace_root)) =
            (project["id"].as_str(), project["workspaceRoot"].as_str())
        else {
            continue;
        };
        if checkout.paths().contains(&workspace_root) {
            project_ids.insert(id.to_owned());
            continue;
        }
        // A project rooted inside the checkout shares it, as a monorepo package does, unless
        // it is its own repository nested there.
        if let Some(root) = &checkout.root
            && workspace_root.starts_with(&format!("{root}/"))
            && repository_root(workspace_root).await.as_ref() == Some(root)
        {
            project_ids.insert(id.to_owned());
        }
    }
    let threads = engine.working_threads().await.unwrap_or_default();
    let mut seen = HashSet::new();
    let titles: Vec<&str> = busy_threads(&checkout, &project_ids, &threads)
        .await
        .into_iter()
        .filter(|thread| seen.insert(thread.id.as_str()))
        .map(|thread| thread.title.as_str())
        .collect();
    if titles.is_empty() {
        return Ok(());
    }
    Err(Failure::fail(&VcsPullError::GitCommandError(
        GitCommandError {
            tag: lit::GitCommandError,
            operation: operation.to_owned(),
            command: "git checkout".into(),
            cwd: cwd.to_owned(),
            argument_count: None,
            exit_code: None,
            stdout_length: None,
            stderr_length: None,
            output_length: None,
            reason: None,
            detail: describe_busy_checkout(&titles),
            cause: None,
        },
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thread(title: &str, project: &str, worktree: Option<&str>) -> WorkingThread {
        WorkingThread {
            id: title.into(),
            title: title.into(),
            project_id: project.into(),
            worktree_path: worktree.map(str::to_owned),
            folder_path: None,
        }
    }

    /// A thread bound to `folder` under a project id no row names.
    fn bound(title: &str, folder: &str) -> WorkingThread {
        WorkingThread {
            folder_path: Some(folder.to_owned()),
            ..thread(title, "project:rowless", None)
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn local_threads_match_by_project_and_worktree_threads_by_path() {
        let threads = [
            thread("local", "a", None),
            thread("same worktree", "b", Some("/worktrees/a")),
            thread("other worktree", "a", Some("/worktrees/b")),
            thread("other project", "c", None),
            // Bound under project `a`, in a folder outside the checkout: not in it.
            WorkingThread {
                folder_path: Some("/elsewhere/folder".into()),
                ..thread("bound elsewhere", "a", None)
            },
        ];
        let titles = |cwd: &str, projects: &[&str]| {
            let checkout = Checkout {
                cwd: cwd.to_owned(),
                root: None,
            };
            let projects: HashSet<String> = projects.iter().map(|p| (*p).to_owned()).collect();
            let threads = &threads;
            async move {
                busy_threads(&checkout, &projects, threads)
                    .await
                    .into_iter()
                    .map(|t| t.title.clone())
                    .collect::<Vec<_>>()
            }
        };
        assert_eq!(titles("/repo", &["a"]).await, ["local"]);
        assert_eq!(titles("/worktrees/a", &[]).await, ["same worktree"]);
    }

    #[test]
    fn the_refusal_names_up_to_two_threads() {
        assert_eq!(
            describe_busy_checkout(&["A"]),
            "'A' is still working in this checkout. Wait for it to finish, or use a worktree for a separate branch."
        );
        assert_eq!(
            describe_busy_checkout(&["A", "B"]),
            "'A' and 'B' are still working in this checkout. Wait for them to finish, or use a worktree for a separate branch."
        );
        assert_eq!(
            describe_busy_checkout(&["A", "B", "C", "D"]),
            "'A', 'B' and 2 more are still working in this checkout. Wait for them to finish, or use a worktree for a separate branch."
        );
    }

    /// Projects and working threads for the guard; every other read is unused.
    struct Working {
        projects: Vec<serde_json::Value>,
        threads: Vec<WorkingThread>,
    }

    impl Engine for Working {
        fn dispatch(
            &self,
            _: conn_contract::Command,
        ) -> conn_engine::BoxFuture<
            '_,
            Result<
                conn_contract::DispatchCommandResult,
                conn_engine::EngineError<conn_contract::DispatchCommandError>,
            >,
        > {
            Box::pin(async { Err(conn_engine::EngineError::Internal("not called".into())) })
        }
        fn subscribe_shell(
            &self,
            _: conn_contract::SubscribeShellInput,
        ) -> conn_engine::BoxFuture<
            '_,
            Result<
                conn_engine::Subscription<
                    conn_contract::ShellStreamItem,
                    conn_contract::GetShellSnapshotError,
                >,
                conn_engine::EngineError<conn_contract::GetShellSnapshotError>,
            >,
        > {
            Box::pin(async { Err(conn_engine::EngineError::Internal("not called".into())) })
        }
        fn subscribe_thread(
            &self,
            _: conn_contract::SubscribeThreadInput,
        ) -> conn_engine::BoxFuture<
            '_,
            Result<
                conn_engine::Subscription<
                    conn_contract::ThreadStreamItem,
                    conn_contract::GetThreadProjectionError,
                >,
                conn_engine::EngineError<conn_contract::GetThreadProjectionError>,
            >,
        > {
            Box::pin(async { Err(conn_engine::EngineError::Internal("not called".into())) })
        }
        fn projects_snapshot(
            &self,
        ) -> conn_engine::BoxFuture<
            '_,
            Result<
                Vec<serde_json::Value>,
                conn_engine::EngineError<conn_contract::GetShellSnapshotError>,
            >,
        > {
            let projects = self.projects.clone();
            Box::pin(async move { Ok(projects) })
        }
        fn working_threads(
            &self,
        ) -> conn_engine::BoxFuture<'_, Result<Vec<WorkingThread>, String>> {
            let threads = self.threads.clone();
            Box::pin(async move { Ok(threads) })
        }
    }

    fn git(cwd: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .current_dir(cwd)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    async fn call(
        table: &crate::table::MethodTable,
        tag: &str,
        input: serde_json::Value,
    ) -> Result<serde_json::Value, Failure> {
        let Some(crate::table::Handler::Unary(call)) = table.get(tag) else {
            panic!("{tag} is not a unary method")
        };
        call(crate::table::CallContext::default(), input).await
    }

    fn refusal(result: Result<serde_json::Value, Failure>) -> String {
        match result {
            Err(Failure::Fail(error)) => {
                assert_eq!(error["_tag"], "GitCommandError", "{error}");
                assert_eq!(error["command"], "git checkout", "{error}");
                error["detail"].as_str().unwrap().to_owned()
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    /// A repository with a monorepo package and its own child repository nested in it.
    fn repository() -> (std::path::PathBuf, String) {
        let root =
            std::env::temp_dir().join(format!("conn-checkout-guard-{}", conn_support::uuid_v4()));
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("packages/app")).unwrap();
        std::fs::create_dir_all(root.join("child")).unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        std::fs::write(root.join("src/a.txt"), "a\n").unwrap();
        std::fs::write(root.join("packages/app/b.txt"), "b\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);
        git(&root, &["branch", "other"]);
        git(&root.join("child"), &["init", "-q", "-b", "main"]);
        let text = root.to_string_lossy().into_owned();
        (root, text)
    }

    fn projects(root: &str) -> Vec<serde_json::Value> {
        vec![
            serde_json::json!({"id": "repo", "workspaceRoot": root}),
            serde_json::json!({"id": "nested", "workspaceRoot": format!("{root}/packages/app")}),
            serde_json::json!({"id": "child", "workspaceRoot": format!("{root}/child")}),
            serde_json::json!({"id": "other", "workspaceRoot": "/elsewhere"}),
        ]
    }

    fn table(engine: Working) -> crate::table::MethodTable {
        let deps = super::super::Deps {
            engine: Some(Arc::new(engine)),
            ..Default::default()
        };
        let mut table = crate::table::MethodTable::new();
        super::super::vcs::register(&mut table, &deps);
        super::super::git::register(&mut table, &deps);
        table
    }

    #[tokio::test(flavor = "current_thread")]
    async fn ref_switches_wait_for_threads_working_in_the_checkout() {
        let (dir, root) = repository();
        let table = table(Working {
            projects: projects(&root),
            threads: vec![
                // Archived or not, the store hands over every thread with an active run.
                thread("nested running", "nested", None),
                thread("archived running", "repo", None),
                thread("other running", "other", None),
                thread("child repository running", "child", None),
                thread("worktree running", "repo", Some("/worktrees/a")),
            ],
        });
        let sub = format!("{root}/src");

        let detail = refusal(
            call(
                &table,
                "vcs.switchRef",
                serde_json::json!({"cwd": sub, "refName": "other"}),
            )
            .await,
        );
        assert_eq!(
            detail,
            "'nested running' and 'archived running' are still working in this checkout. Wait for them to finish, or use a worktree for a separate branch."
        );
        refusal(
            call(
                &table,
                "vcs.createRef",
                serde_json::json!({"cwd": root, "refName": "new", "switchRef": true}),
            )
            .await,
        );
        refusal(
            call(
                &table,
                "git.preparePullRequestThread",
                serde_json::json!({"cwd": root, "reference": "1", "mode": "local"}),
            )
            .await,
        );
        // Nothing moved: HEAD still names main.
        let head = conn_vcs::repo::current_branch(&dir).await.unwrap();
        assert_eq!(head.as_deref(), Some("main"));

        // A ref created without a switch moves no thread.
        call(
            &table,
            "vcs.createRef",
            serde_json::json!({"cwd": root, "refName": "kept"}),
        )
        .await
        .unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_checkout_without_working_threads_switches() {
        let (dir, root) = repository();
        let table = table(Working {
            projects: projects(&root),
            threads: vec![
                thread("other running", "other", None),
                thread("child repository running", "child", None),
                thread("worktree running", "repo", Some("/worktrees/a")),
            ],
        });
        call(
            &table,
            "vcs.switchRef",
            serde_json::json!({"cwd": root, "refName": "other"}),
        )
        .await
        .unwrap();
        let head = conn_vcs::repo::current_branch(&dir).await.unwrap();
        assert_eq!(head.as_deref(), Some("other"));
        // The worktree thread's own checkout is busy, though.
        let detail = refusal(
            assert_checkout_idle(
                Some(
                    &(Arc::new(Working {
                        projects: vec![],
                        threads: vec![thread("worktree running", "repo", Some("/worktrees/a"))],
                    }) as Arc<dyn Engine>),
                ),
                "test",
                "/worktrees/a",
            )
            .await
            .map(|()| serde_json::Value::Null),
        );
        assert!(
            detail.starts_with("'worktree running' is still working"),
            "{detail}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A busy bound thread whose folder fails its disk check is matched by its stored path:
    /// gone or replaced by a link, a folder inside the checkout still blocks a switch, and
    /// one outside it does not. A rowless bound thread in an independent repository nested in
    /// the checkout does not block it.
    #[tokio::test(flavor = "current_thread")]
    async fn rowless_files_vcs_guard_unverifiable_folder_is_matched_by_its_path() {
        let (dir, root) = repository();
        let outside = dir.with_extension("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("packages/link")).unwrap();
        let guard = |threads: Vec<WorkingThread>| {
            let engine = Arc::new(Working {
                projects: vec![],
                threads,
            }) as Arc<dyn Engine>;
            let root = root.clone();
            async move { assert_checkout_idle(Some(&engine), "test", &root).await }
        };
        for folder in [
            format!("{root}/packages/gone"),
            format!("{root}/packages/link"),
        ] {
            let result = guard(vec![bound("unverified", &folder)]).await;
            let detail = refusal(result.map(|()| serde_json::Value::Null));
            assert!(
                detail.starts_with("'unverified' is still working"),
                "{folder}: {detail}"
            );
        }
        for folder in [
            format!("{root}/child"),
            "/elsewhere/gone".to_owned(),
            String::new(),
            outside.to_string_lossy().into_owned(),
        ] {
            assert!(
                guard(vec![bound("apart", &folder)]).await.is_ok(),
                "{folder:?} blocked the switch"
            );
        }
        // A verified rowless folder in a package of the checkout blocks it.
        let package = format!("{root}/packages/app");
        assert!(guard(vec![bound("package", &package)]).await.is_err());
        let _ = std::fs::remove_dir_all(&outside);
        let _ = std::fs::remove_dir_all(dir);
    }
}
