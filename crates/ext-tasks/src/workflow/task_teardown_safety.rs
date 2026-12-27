//! A merged, parked task normally skips the work read. Other ends check Conn Server's work snapshot,
//! with one safety wake if needed. Unsaved or unknown work holds the end unless forced.

use super::*;
use crate::teardown::{self, EndInput};

const WORKSPACE: &str = orbit_proto::INSTANCE_WORKSPACE;

fn calls_of(fake: &Fake, step: &str) -> usize {
    fake.calls().iter().filter(|call| **call == step).count()
}

/// A published task waiting for review on its open pull request, with its task instance `power`.
async fn waiting(power: &'static str) -> (Row, Arc<Fake>) {
    let group = task_with_instance().await;
    published(&group).await;
    let fake = fake(power).await;
    (tasks::find(group.id).await.unwrap(), fake)
}

async fn merge(task: i64) {
    tasks_store::sql("UPDATE tasks SET merged_at = ?2 WHERE id = ?1")
        .unwrap()
        .bind(task)
        .bind(tasks_store::ts(Utc::now()))
        .statement()
        .await
        .unwrap();
}

/// The task is still open with its task instance, flagged `unsaved_work` with a message that names `needle`.
async fn held(fake: &Fake, task: i64, needle: &str) -> String {
    let row = tasks::find(task).await.unwrap();
    assert_eq!(
        tasks::status_of(&row).unwrap(),
        TaskStatus::WaitingForReview
    );
    assert_eq!(
        tasks_store::task_instance(task)
            .await
            .unwrap()
            .and_then(|binding| binding.instance_id),
        Some(INSTANCE)
    );
    assert_eq!(calls_of(fake, "instance_destroy"), 0, "{:?}", fake.calls());
    let attention = row.attention.expect("the end flags unsaved_work");
    assert_eq!(attention.reason, AttentionReason::UnsavedWork);
    let message = attention.message.unwrap();
    assert!(message.contains(needle), "{needle:?} in {message}");
    assert!(message.contains("force: true"), "{message}");
    message
}

async fn ended(task: i64, status: TaskStatus) {
    let row = tasks::find(task).await.unwrap();
    assert_eq!(tasks::status_of(&row).unwrap(), status);
    assert!(tasks_store::task_instance(task).await.unwrap().is_none());
}

// ---- the evaluator ----

fn expected() -> Vec<Vec<&'static str>> {
    vec![vec![WORKSPACE]]
}

#[test]
fn task_teardown_safety_a_clean_task_checkout_is_safe() {
    assert_eq!(
        teardown::problems(&clean_work(), &expected(), None),
        Vec::<String>::new()
    );
}

#[test]
fn task_teardown_safety_every_kind_of_unsaved_or_unknown_work_is_a_problem() {
    let cases: Vec<(&str, orbit_proto::conn::Work, &str)> = vec![
        (
            "dirty",
            conn_server_work("dirty", &[checkout_row(WORKSPACE, &["src/lib.rs"], 0, 0)]),
            "1 uncommitted or untracked file(s) (src/lib.rs)",
        ),
        (
            "untracked",
            conn_server_work(
                "dirty",
                &[checkout_row(WORKSPACE, &["notes.txt", "new/"], 0, 0)],
            ),
            "2 uncommitted or untracked file(s) (notes.txt, new/)",
        ),
        (
            "unpushed",
            conn_server_work("dirty", &[checkout_row(WORKSPACE, &[], 3, 0)]),
            "3 unpushed commit(s)",
        ),
        (
            "stashed",
            conn_server_work("dirty", &[checkout_row(WORKSPACE, &[], 0, 1)]),
            "1 stash(es)",
        ),
        (
            // Conn Server reads a checkout that is not a repository as clean overall.
            "not_a_repository",
            conn_server_work(
                "clean",
                &[
                    json!({"path": WORKSPACE, "projectId": "p1", "threadIds": [],
                            "work": null, "reason": "not_a_repository"}),
                ],
            ),
            "could not be read (not_a_repository)",
        ),
        (
            "git_failed",
            conn_server_work(
                "unknown",
                &[
                    json!({"path": WORKSPACE, "projectId": "p1", "threadIds": [],
                            "work": null, "reason": "git_failed"}),
                ],
            ),
            "could not be read (git_failed)",
        ),
        (
            // Conn Server reads an empty list as clean overall.
            "missing binding",
            conn_server_work("clean", &[]),
            "did not report the task checkout /srv/workspace",
        ),
        (
            "another checkout",
            conn_server_work("clean", &[checkout_row("/srv/other", &[], 0, 0)]),
            "did not report the task checkout",
        ),
        (
            "truncated",
            truncated_work("unknown", &[checkout_row(WORKSPACE, &[], 0, 0)]),
            "truncated",
        ),
        (
            "unknown summary",
            conn_server_work("something_new", &[checkout_row(WORKSPACE, &[], 0, 0)]),
            "Conn Server reported the work as unknown",
        ),
        (
            "a thread worktree holds work",
            conn_server_work(
                "dirty",
                &[
                    checkout_row(WORKSPACE, &[], 0, 0),
                    checkout_row("/srv/workspace/.worktrees/t1", &["a.rs"], 0, 0),
                ],
            ),
            "/srv/workspace/.worktrees/t1 holds 1 uncommitted",
        ),
        (
            "a checkout state Hub does not know",
            conn_server_work(
                "clean",
                &[{
                    let mut row = checkout_row(WORKSPACE, &[], 0, 0);
                    row["work"]["state"] = json!("conflicted");
                    row
                }],
            ),
            "an unknown work state",
        ),
        (
            "a clean state that lists work",
            conn_server_work(
                "clean",
                &[{
                    let mut row = checkout_row(WORKSPACE, &["x"], 0, 0);
                    row["work"]["state"] = json!("clean");
                    row
                }],
            ),
            "1 uncommitted",
        ),
    ];
    for (case, work, needle) in cases {
        let problems = teardown::problems(&work, &expected(), None);
        assert!(
            problems.iter().any(|problem| problem.contains(needle)),
            "{case}: {needle:?} in {problems:?}"
        );
    }
}

#[test]
fn task_teardown_safety_a_macos_checkout_may_be_named_by_its_canonical_path() {
    let work = conn_server_work(
        "clean",
        &[checkout_row("/Users/Shared/srv/workspace", &[], 0, 0)],
    );
    let macos = vec![vec![WORKSPACE, "/Users/Shared/srv/workspace"]];
    assert_eq!(
        teardown::problems(&work, &macos, None),
        Vec::<String>::new()
    );
    assert_ne!(
        teardown::problems(&work, &expected(), None),
        Vec::<String>::new()
    );
}

// ---- published commits ----

const MACOS_WORKSPACE: &str = "/Users/Shared/srv/workspace";

/// The commit Orbit recorded as published for the task.
fn saved() -> Commit {
    Commit::parse(HEAD).unwrap()
}

/// A checkout at `path` on branch `task-1` at [`HEAD`] whose `unpushed` commits are all HEAD's, as Conn Server reads a task
/// branch Orbit pushed from Hub: dirty, as the guest has no remote-tracking ref for it.
fn published_row(path: &str, unpushed: u64) -> serde_json::Value {
    let mut row = checkout_row(path, &[], unpushed, 0);
    row["work"]["unpushed"]["branches"] = json!([{"name": "task-1", "count": unpushed}]);
    row
}

#[test]
fn task_teardown_safety_published_commits_on_linux_and_macos_are_saved() {
    for (path, expected) in [
        (WORKSPACE, expected()),
        (MACOS_WORKSPACE, vec![vec![WORKSPACE, MACOS_WORKSPACE]]),
    ] {
        let work = conn_server_work("dirty", &[published_row(path, 4)]);
        assert_eq!(
            teardown::problems(&work, &expected, Some(&saved())),
            Vec::<String>::new(),
            "{path}"
        );
        // The same commits are not known to be saved when Orbit recorded no publication.
        let problems = teardown::problems(&work, &expected, None);
        assert!(
            problems.iter().any(|p| p.contains("4 unpushed commit(s)")),
            "{path}: {problems:?}"
        );
    }
    // Conn Server may name the commit in upper case.
    let mut row = published_row(WORKSPACE, 2);
    row["work"]["headCommit"] = json!(HEAD.to_ascii_uppercase());
    let work = conn_server_work("dirty", &[row]);
    assert_eq!(
        teardown::problems(&work, &expected(), Some(&saved())),
        Vec::<String>::new()
    );
}

/// `n` of HEAD's unpushed commits, as Conn Server lists them.
fn listed_commits(n: usize) -> serde_json::Value {
    json!(
        (0..n)
            .map(|i| json!({"sha": HEAD, "subject": format!("commit {i}")}))
            .collect::<Vec<_>>()
    )
}

#[test]
fn task_teardown_safety_a_long_published_branch_is_saved_although_conn_server_truncates_it() {
    let mut row = published_row(WORKSPACE, 27);
    // Conn Server lists HEAD's newest 20 commits.
    row["work"]["unpushed"]["commits"] = listed_commits(20);
    row["work"]["unpushed"]["truncated"] = json!(true);
    let work = conn_server_work("dirty", &[row]);
    assert_eq!(
        teardown::problems(&work, &expected(), Some(&saved())),
        Vec::<String>::new()
    );
}

#[test]
fn task_teardown_safety_published_commits_never_hide_other_work() {
    let with = |change: &dyn Fn(&mut serde_json::Value)| {
        let mut row = published_row(WORKSPACE, 4);
        change(&mut row);
        row
    };
    let cases: Vec<(&str, orbit_proto::conn::Work, &str)> = vec![
        (
            "a commit after the publication",
            conn_server_work(
                "dirty",
                &[with(&|row| {
                    row["work"]["headCommit"] = json!("89abcdef0123456789abcdef0123456789abcdef");
                })],
            ),
            "4 unpushed commit(s)",
        ),
        (
            "uncommitted files",
            conn_server_work(
                "dirty",
                &[with(&|row| {
                    row["work"]["uncommitted"]["files"] = json!(1);
                    row["work"]["uncommitted"]["paths"] = json!(["wip.rs"]);
                })],
            ),
            "1 uncommitted or untracked file(s) (wip.rs)",
        ),
        (
            "uncommitted files beyond the list",
            conn_server_work(
                "dirty",
                &[with(&|row| {
                    row["work"]["uncommitted"]["truncated"] = json!(true);
                })],
            ),
            "truncated",
        ),
        (
            "a stash",
            conn_server_work("dirty", &[with(&|row| row["work"]["stashes"] = json!(1))]),
            "1 stash(es)",
        ),
        (
            "another branch with an unpushed commit",
            conn_server_work(
                "dirty",
                &[with(&|row| {
                    row["work"]["unpushed"]["count"] = json!(5);
                    row["work"]["unpushed"]["branches"] =
                        json!([{"name": "task-1", "count": 4}, {"name": "spike", "count": 1}]);
                })],
            ),
            "5 unpushed commit(s)",
        ),
        (
            "a detached HEAD",
            conn_server_work("dirty", &[with(&|row| row["work"]["branch"] = json!(null))]),
            "4 unpushed commit(s)",
        ),
        (
            "a branch Conn Server does not list",
            conn_server_work(
                "dirty",
                &[with(&|row| {
                    row["work"]["unpushed"]["branches"] = json!([]);
                    row["work"]["unpushed"]["truncated"] = json!(true);
                })],
            ),
            "4 unpushed commit(s)",
        ),
        (
            "a branch listed with another count",
            conn_server_work(
                "dirty",
                &[with(&|row| {
                    row["work"]["unpushed"]["branches"] = json!([{"name": "task-1", "count": 3}]);
                })],
            ),
            "4 unpushed commit(s)",
        ),
        (
            // The aggregate count fell back to HEAD's, but Conn Server lists another branch with unpushed commits.
            "a second branch listed although the counts agree",
            conn_server_work(
                "dirty",
                &[with(&|row| {
                    row["work"]["unpushed"]["branches"] =
                        json!([{"name": "task-1", "count": 4}, {"name": "wip", "count": 2}]);
                })],
            ),
            "4 unpushed commit(s)",
        ),
        (
            // Every one of HEAD's commits is listed, so the truncation hides branches, not HEAD's commits.
            "a truncated branch list",
            conn_server_work(
                "dirty",
                &[with(&|row| {
                    row["work"]["unpushed"]["commits"] = listed_commits(4);
                    row["work"]["unpushed"]["truncated"] = json!(true);
                })],
            ),
            "4 unpushed commit(s)",
        ),
        (
            "a thread worktree with unpushed commits",
            conn_server_work(
                "dirty",
                &[
                    published_row(WORKSPACE, 4),
                    published_row("/srv/workspace/.worktrees/t1", 2),
                ],
            ),
            "/srv/workspace/.worktrees/t1 holds 2 unpushed commit(s)",
        ),
        (
            "an unknown checkout state",
            conn_server_work(
                "dirty",
                &[with(&|row| row["work"]["state"] = json!("conflicted"))],
            ),
            "an unknown work state",
        ),
        (
            "an unknown summary",
            conn_server_work("something_new", &[published_row(WORKSPACE, 4)]),
            "Conn Server reported the work as unknown",
        ),
        (
            "unread checkouts",
            truncated_work("dirty", &[published_row(WORKSPACE, 4)]),
            "truncated",
        ),
        (
            "a missing task checkout",
            conn_server_work("dirty", &[published_row("/srv/other", 4)]),
            "did not report the task checkout",
        ),
    ];
    for (case, work, needle) in cases {
        let problems = teardown::problems(&work, &expected(), Some(&saved()));
        assert!(
            problems.iter().any(|problem| problem.contains(needle)),
            "{case}: {needle:?} in {problems:?}"
        );
    }
}

#[test]
fn task_teardown_safety_the_safety_wake_has_its_own_short_deadline() {
    assert_eq!(
        teardown::TEARDOWN_SAFETY_WAKE_TIMEOUT,
        Duration::from_secs(60)
    );
}

// ---- the optional body ----

#[test]
fn task_teardown_safety_an_empty_body_stays_valid_and_force_is_recorded() {
    for body in [&b""[..], b"  \n", b"{}", br#"{"force": false}"#] {
        let input = EndInput::parse(body).unwrap();
        assert!(!input.force, "{}", String::from_utf8_lossy(body));
        assert_eq!(input.operation_input(7), json!({"task_id": 7}));
    }
    let forced = EndInput::parse(br#"{"force": true}"#).unwrap();
    assert!(forced.force);
    assert_eq!(
        forced.operation_input(7),
        json!({"task_id": 7, "force": true})
    );
    for body in [
        &br#"{"force": "yes"}"#[..],
        br#"{"force": null}"#,
        br#"{"force": true, "why": "x"}"#,
        b"[]",
        b"force",
    ] {
        assert_eq!(
            EndInput::parse(body).unwrap_err().code,
            "validation_failed",
            "{}",
            String::from_utf8_lossy(body)
        );
    }
}

// ---- awake task instances ----

#[laravel::test(app = app)]
async fn task_teardown_safety_a_clean_task_instance_is_removed(_app: Application) {
    let (group, fake) = waiting("awake").await;
    lifecycle::close(
        &fake.host(),
        group.id,
        lifecycle::End::Cancel,
        teardown::Check::Work,
    )
    .await
    .unwrap();
    let calls = fake.calls();
    let read = calls.iter().position(|c| *c == "task_work").unwrap();
    let destroyed = calls.iter().position(|c| *c == "instance_destroy").unwrap();
    assert!(read < destroyed, "{calls:?}");
    assert_eq!(calls_of(&fake, "instance_wake"), 0);
    ended(group.id, TaskStatus::Cancelled).await;
}

#[laravel::test(app = app)]
async fn task_teardown_safety_unsaved_or_unknown_work_keeps_the_task_instance(_app: Application) {
    let (group, fake) = waiting("awake").await;
    // A merged task: `task:complete` publishes nothing and ends it as the merge's own end does.
    merge(group.id).await;
    let replies: Vec<(HostResult<orbit_proto::conn::Work>, &str)> = vec![
        (
            Ok(conn_server_work(
                "dirty",
                &[checkout_row(WORKSPACE, &["src/lib.rs"], 0, 0)],
            )),
            "uncommitted or untracked",
        ),
        (
            Ok(conn_server_work(
                "dirty",
                &[checkout_row(WORKSPACE, &["untracked.txt"], 0, 0)],
            )),
            "untracked.txt",
        ),
        (
            Ok(conn_server_work(
                "dirty",
                &[checkout_row(WORKSPACE, &[], 2, 0)],
            )),
            "2 unpushed commit(s)",
        ),
        (
            Ok(conn_server_work(
                "clean",
                &[
                    json!({"path": WORKSPACE, "projectId": null, "threadIds": [],
                            "work": null, "reason": "not_a_repository"}),
                ],
            )),
            "not_a_repository",
        ),
        (
            Ok(conn_server_work("clean", &[])),
            "did not report the task checkout",
        ),
        (
            Ok(truncated_work(
                "unknown",
                &[checkout_row(WORKSPACE, &[], 0, 0)],
            )),
            "truncated",
        ),
        (
            Err(Refusal::new(
                502,
                "conn.work_failed",
                "conn.timed_out: Conn did not answer the work request in time",
            )),
            "could not be read, so it is unknown",
        ),
    ];
    // The merge is the task's result: a cancel is refused before any read.
    let refused = lifecycle::close(
        &fake.host(),
        group.id,
        lifecycle::End::Cancel,
        teardown::Check::Work,
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code, "tasks.not_cancellable");
    assert_eq!(calls_of(&fake, "task_work"), 0);
    for (reply, needle) in replies.clone() {
        *fake.work_reply.lock().unwrap() = Some(reply);
        let refused = lifecycle::close(
            &fake.host(),
            group.id,
            lifecycle::End::Complete,
            teardown::Check::Work,
        )
        .await
        .unwrap_err();
        assert_eq!(refused.code, teardown::HELD, "{needle}");
        assert!(refused.message.contains(needle), "{}", refused.message);
        held(&fake, group.id, needle).await;
    }
    // An awake task instance is read, never woken.
    assert_eq!(calls_of(&fake, "instance_wake"), 0);

    // Saved and pushed: the repeated end removes it.
    *fake.work_reply.lock().unwrap() = None;
    lifecycle::close(
        &fake.host(),
        group.id,
        lifecycle::End::Complete,
        teardown::Check::Work,
    )
    .await
    .unwrap();
    assert_eq!(calls_of(&fake, "instance_destroy"), 1);
    ended(group.id, TaskStatus::Completed).await;
}

#[laravel::test(app = app)]
async fn task_teardown_safety_a_merged_task_at_its_published_commit_is_removed(_app: Application) {
    let (group, fake) = waiting("awake").await;
    merge(group.id).await;
    // Orbit pushed the task branch from Hub: Conn Server counts its four commits as unpushed and the checkout as dirty.
    *fake.work_reply.lock().unwrap() = Some(Ok(conn_server_work(
        "dirty",
        &[published_row(WORKSPACE, 4)],
    )));
    lifecycle::close(
        &fake.host(),
        group.id,
        lifecycle::End::Complete,
        teardown::Check::Work,
    )
    .await
    .unwrap();
    assert_eq!(calls_of(&fake, "task_work"), 1);
    assert_eq!(calls_of(&fake, "instance_destroy"), 1);
    ended(group.id, TaskStatus::Completed).await;
}

#[laravel::test(app = app)]
async fn task_teardown_safety_a_commit_after_the_publication_keeps_the_task_instance(
    _app: Application,
) {
    let (group, fake) = waiting("awake").await;
    merge(group.id).await;
    let mut row = published_row(WORKSPACE, 5);
    row["work"]["headCommit"] = json!("89abcdef0123456789abcdef0123456789abcdef");
    *fake.work_reply.lock().unwrap() = Some(Ok(conn_server_work("dirty", &[row])));
    let refused = lifecycle::close(
        &fake.host(),
        group.id,
        lifecycle::End::Complete,
        teardown::Check::Work,
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code, teardown::HELD);
    held(&fake, group.id, "5 unpushed commit(s)").await;
}

#[laravel::test(app = app)]
async fn task_teardown_safety_unpushed_commits_of_an_unpublished_task_keep_the_task_instance(
    _app: Application,
) {
    let (group, fake) = waiting("awake").await;
    tasks_store::sql("DELETE FROM task_publications WHERE task_id = ?1")
        .unwrap()
        .bind(group.id)
        .statement()
        .await
        .unwrap();
    *fake.work_reply.lock().unwrap() = Some(Ok(conn_server_work(
        "dirty",
        &[published_row(WORKSPACE, 4)],
    )));
    let refused = lifecycle::close(
        &fake.host(),
        group.id,
        lifecycle::End::Cancel,
        teardown::Check::Work,
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code, teardown::HELD);
    held(&fake, group.id, "4 unpushed commit(s)").await;
}

#[laravel::test(app = app)]
async fn task_teardown_safety_an_empty_body_end_runs_the_check_as_before(_app: Application) {
    let (group, fake) = waiting("awake").await;
    *fake.work_reply.lock().unwrap() = Some(Ok(conn_server_work(
        "dirty",
        &[checkout_row(WORKSPACE, &[], 1, 0)],
    )));
    lifecycle::end(
        fake.host(),
        group.id,
        lifecycle::End::Cancel,
        EndInput::parse(b"").unwrap(),
    )
    .await
    .unwrap();
    woken(&fake).await;
    let (_, kind, input) = fake.operation_inputs().pop().unwrap();
    assert_eq!(kind, lifecycle::CANCEL);
    assert_eq!(input, json!({"task_id": group.id}));
    held(&fake, group.id, "1 unpushed commit(s)").await;
}

#[laravel::test(app = app)]
async fn task_teardown_safety_force_removes_unsaved_work_with_a_recorded_warning(
    _app: Application,
) {
    let (group, fake) = waiting("awake").await;
    *fake.work_reply.lock().unwrap() = Some(Ok(conn_server_work(
        "dirty",
        &[checkout_row(WORKSPACE, &["src/lib.rs"], 4, 0)],
    )));
    // Held first: the operator then forces it.
    lifecycle::close(
        &fake.host(),
        group.id,
        lifecycle::End::Cancel,
        teardown::Check::Work,
    )
    .await
    .unwrap_err();
    let reads = calls_of(&fake, "task_work");

    lifecycle::end(
        fake.host(),
        group.id,
        lifecycle::End::Cancel,
        EndInput::parse(br#"{"force": true}"#).unwrap(),
    )
    .await
    .unwrap();
    woken(&fake).await;
    let (id, kind, input) = fake.operation_inputs().pop().unwrap();
    assert_eq!(kind, lifecycle::CANCEL);
    assert_eq!(input, json!({"task_id": group.id, "force": true}));
    let output = fake.outputs.lock().unwrap().get(&id).cloned().unwrap();
    assert_eq!(output["force"], true);
    assert_eq!(output["warning"], teardown::FORCED);
    assert!(
        output["warning"].as_str().unwrap().contains("unpushed"),
        "{output}"
    );
    assert_eq!(calls_of(&fake, "task_work"), reads, "force reads nothing");
    assert_eq!(calls_of(&fake, "instance_destroy"), 1);
    ended(group.id, TaskStatus::Cancelled).await;
}

#[laravel::test(app = app)]
async fn task_teardown_safety_force_never_skips_the_task_lock_or_the_end_checks(_app: Application) {
    let (group, fake) = waiting("awake").await;
    // Another request holds the task: a forced end is refused as any end is.
    fake.busy.lock().unwrap().push(group.id.to_string());
    let refused = lifecycle::end(
        fake.host(),
        group.id,
        lifecycle::End::Cancel,
        EndInput::parse(br#"{"force": true}"#).unwrap(),
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code, "extension.busy");
    fake.busy.lock().unwrap().clear();
    // A completed task is not cancelled, forced or not.
    merge(group.id).await;
    lifecycle::close(
        &fake.host(),
        group.id,
        lifecycle::End::Complete,
        teardown::Check::Skip,
    )
    .await
    .unwrap();
    let refused = lifecycle::end(
        fake.host(),
        group.id,
        lifecycle::End::Cancel,
        EndInput::parse(br#"{"force": true}"#).unwrap(),
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code, "tasks.not_cancellable");
}

// ---- parked task instances ----

async fn completes_parked(fake: &Arc<Fake>, task: i64) {
    let previous_wakes = wake_operations(fake);
    crate::merged::run_for_test(task).await.unwrap();
    let (id, kind, _) = fake.operation_inputs().pop().unwrap();
    assert_eq!(kind, crate::merged::KIND);
    assert_eq!(
        fake.settle(id).await.unwrap().status,
        OperationStatus::Succeeded
    );
    wake::settled_claims().await;
    ended(task, TaskStatus::Completed).await;
    assert!(!tasks_store::wake_requested(task).await.unwrap());
    assert_eq!(wake_operations(fake), previous_wakes);
    assert_eq!(calls_of(fake, "instance_wake"), 0);
    assert_eq!(calls_of(fake, "task_work"), 0);
    assert_eq!(calls_of(fake, "instance_destroy"), 1);
}

async fn teardown_steps() {
    tasks_store::sql("INSERT INTO project_teardown_steps (project_id) VALUES (1)")
        .unwrap()
        .statement()
        .await
        .unwrap();
}

#[laravel::test(app = app)]
async fn task_teardown_safety_merged_parked_linux_completes_without_wake(_app: Application) {
    let (group, fake) = waiting("asleep").await;
    teardown_steps().await;
    merge(group.id).await;
    completes_parked(&fake, group.id).await;
}

#[laravel::test(app = app)]
async fn task_teardown_safety_merged_parked_mac_completes_without_wake_or_slot(_app: Application) {
    let (group, fake) = waiting("asleep").await;
    mac_vm(&fake, group.id).await;
    tasks_store::sql(
        "INSERT INTO tasks (id, project_id, number, title, brief, status, created_at, updated_at)
        VALUES (11,1,11,'one','work','running','t','t'),(12,1,12,'two','work','running','t','t')",
    )
    .unwrap()
    .statement()
    .await
    .unwrap();
    tasks_store::sql(
        "INSERT INTO task_instances (task_id,name,host,slot_taken_at)
        VALUES (11,'one','mini','t'),(12,'two','mini','t')",
    )
    .unwrap()
    .statement()
    .await
    .unwrap();
    merge(group.id).await;
    completes_parked(&fake, group.id).await;
    for other in [11, 12] {
        assert!(
            tasks_store::task_instance(other)
                .await
                .unwrap()
                .unwrap()
                .slot_held
        );
    }
}

#[laravel::test(app = app)]
async fn task_teardown_safety_pending_merged_wake_completes_without_waking(_app: Application) {
    let (group, fake) = waiting("asleep").await;
    mac_vm(&fake, group.id).await;
    merge(group.id).await;
    assert!(
        tasks_store::request_safety_wake(group.id, "complete", Utc::now())
            .await
            .unwrap()
    );
    let node = fake.node("mini").await.unwrap().unwrap();
    assert!(
        tasks_store::claim_vm_slot(group.id, INSTANCE, &node)
            .await
            .unwrap()
    );
    // A recorded running wake keeps this end even though the VM still reports asleep.
    let running = fake.ended_operation(wake::KIND, OperationStatus::Running, None);
    tasks_store::set_wake_operation(group.id, Some(&running.to_string()))
        .await
        .unwrap();
    crate::merged::run_for_test(group.id).await.unwrap();
    assert_eq!(completions(&fake), []);
    assert_eq!(
        wake::running(&*fake, group.id).await.unwrap(),
        Some(running)
    );
    assert!(tasks_store::wake_requested(group.id).await.unwrap());
    assert!(
        tasks_store::task_instance(group.id)
            .await
            .unwrap()
            .unwrap()
            .slot_held
    );

    // A restart interrupted admission before the VM started. Its last power order is a confirmed stop.
    fake.interrupt(running).await;
    mac_power("instance.sleep", Some("asleep")).await.unwrap();
    let task = group.id;
    *fake.before_destroy.lock().unwrap() = Some(Arc::new(move || {
        Box::pin(async move {
            assert_eq!(tasks_store::teardown(task).await.unwrap(), None);
            assert!(!tasks_store::wake_requested(task).await.unwrap());
            assert!(
                !tasks_store::task_instance(task)
                    .await
                    .unwrap()
                    .unwrap()
                    .slot_held
            );
        })
    }));
    completes_parked(&fake, group.id).await;
    assert_eq!(tasks_store::teardown(group.id).await.unwrap(), None);
}

#[laravel::test(app = app)]
async fn task_teardown_safety_merged_parked_mac_with_teardown_steps_still_wakes(_app: Application) {
    let (group, fake) = waiting("asleep").await;
    mac_vm(&fake, group.id).await;
    teardown_steps().await;
    merge(group.id).await;
    let refused = lifecycle::close(
        &fake.host(),
        group.id,
        lifecycle::End::Complete,
        teardown::Check::Work,
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code, teardown::WAKING);
    woken(&fake).await;
    ended(group.id, TaskStatus::Completed).await;
    assert_eq!(calls_of(&fake, "instance_wake"), 1);
    // It sends no turn, so outdated review tools cannot fail it.
    assert_eq!(*fake.wake_files.lock().unwrap(), [Vec::new()]);
    assert_eq!(calls_of(&fake, "task_work"), 1);
}

#[laravel::test(app = app)]
async fn task_teardown_safety_cancel_parked_linux_still_requests_safety_wake(_app: Application) {
    let (group, fake) = waiting("asleep").await;

    // A read never wakes the parked task instance.
    let row = tasks::find(group.id).await.unwrap();
    let binding = tasks_store::task_instance(group.id).await.unwrap();
    let ask = orbit_extension::TaskPageAsk {
        instances: vec![INSTANCE],
        ..Default::default()
    };
    let fleet = fake.host().task_page(&ask).await.unwrap();
    let observed = wake::observe(
        Some(&fleet),
        &row,
        TaskStatus::WaitingForReview,
        binding.as_ref(),
        &wake::WakeRecord::default(),
    );
    assert_eq!(
        observed.state,
        orbit_hub_operations::task::TaskInstanceState::Asleep
    );
    assert_eq!(calls_of(&fake, "instance_wake"), 0);

    // The end waits for its one safety wake without the task lock: it answers at once, before the wake ends.
    let gate = Arc::new(tokio::sync::Notify::new());
    *fake.gate.lock().unwrap() = Some(Arc::clone(&gate));
    let refused = lifecycle::close(
        &fake.host(),
        group.id,
        lifecycle::End::Cancel,
        teardown::Check::Work,
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code, teardown::WAKING);
    assert_eq!(calls_of(&fake, "instance_destroy"), 0);
    assert_eq!(calls_of(&fake, "task_work"), 0);
    assert_eq!(
        tasks_store::teardown(group.id).await.unwrap().as_deref(),
        Some("cancel")
    );
    assert!(tasks_store::wake_requested(group.id).await.unwrap());

    *fake.gate.lock().unwrap() = None;
    gate.notify_one();
    woken(&fake).await;
    assert_eq!(calls_of(&fake, "instance_wake"), 1);
    // The wake's end ran the end again: the work was read on the awake task instance, then it was removed.
    assert_eq!(
        fake.work_reads.lock().unwrap().first().map(String::as_str),
        Some("awake")
    );
    assert!(calls_of(&fake, "instance_destroy") >= 1);
    ended(group.id, TaskStatus::Cancelled).await;
    let kinds: Vec<String> = fake
        .operation_inputs()
        .into_iter()
        .map(|(_, kind, _)| kind)
        .collect();
    assert!(kinds.contains(&wake::KIND.to_owned()), "{kinds:?}");
    assert!(kinds.contains(&lifecycle::CANCEL.to_owned()), "{kinds:?}");
}

#[laravel::test(app = app)]
async fn task_teardown_safety_a_cancelled_parked_task_with_unsaved_work_is_kept_awake(
    _app: Application,
) {
    let (group, fake) = waiting("asleep").await;
    *fake.work_reply.lock().unwrap() = Some(Ok(conn_server_work(
        "dirty",
        &[checkout_row(WORKSPACE, &["wip.rs"], 0, 0)],
    )));
    let refused = lifecycle::close(
        &fake.host(),
        group.id,
        lifecycle::End::Cancel,
        teardown::Check::Work,
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code, teardown::WAKING);
    woken(&fake).await;
    assert_eq!(calls_of(&fake, "instance_wake"), 1);
    held(&fake, group.id, "wip.rs").await;
    assert_eq!(fake.power(), "awake");
    assert_eq!(tasks_store::teardown(group.id).await.unwrap(), None);
    assert!(!tasks_store::wake_requested(group.id).await.unwrap());

    // A retry reads the awake task instance again and wakes nothing.
    lifecycle::close(
        &fake.host(),
        group.id,
        lifecycle::End::Cancel,
        teardown::Check::Work,
    )
    .await
    .unwrap_err();
    assert_eq!(calls_of(&fake, "instance_wake"), 1);
    held(&fake, group.id, "wip.rs").await;
}

#[laravel::test(app = app)]
async fn mac_safety_wake_waits_for_its_host_then_checks_work(_app: Application) {
    let (group, fake) = waiting("asleep").await;
    mac_vm(&fake, group.id).await;
    *fake.node_offline.lock().unwrap() = true;
    *fake.work_reply.lock().unwrap() = Some(Ok(conn_server_work(
        "dirty",
        &[checkout_row(WORKSPACE, &["wip.rs"], 0, 0)],
    )));
    let refused = lifecycle::close(
        &fake.host(),
        group.id,
        lifecycle::End::Cancel,
        teardown::Check::Work,
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code, teardown::WAKING);
    wake::settled_claims().await;
    assert_eq!(calls_of(&fake, "instance_wake"), 0);
    assert!(
        !tasks_store::task_instance(group.id)
            .await
            .unwrap()
            .unwrap()
            .slot_held
    );
    *fake.node_offline.lock().unwrap() = false;
    wake::drain_mac(&fake.host()).await.unwrap();
    woken(&fake).await;
    assert_eq!(calls_of(&fake, "instance_wake"), 1);
    held(&fake, group.id, "wip.rs").await;
    assert!(
        tasks_store::task_instance(group.id)
            .await
            .unwrap()
            .unwrap()
            .slot_held
    );
}

#[laravel::test(app = app)]
async fn task_teardown_safety_a_safety_wake_that_times_out_holds_unknown_work_and_never_wakes_again(
    _app: Application,
) {
    let (group, fake) = waiting("asleep").await;
    // The node never finishes the wake.
    let gate = Arc::new(tokio::sync::Notify::new());
    *fake.gate.lock().unwrap() = Some(gate);
    let refused = lifecycle::close(
        &fake.host(),
        group.id,
        lifecycle::End::Cancel,
        teardown::Check::Work,
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code, teardown::WAKING);
    woken(&fake).await;
    assert_eq!(calls_of(&fake, "instance_wake"), 1);
    let message = held(&fake, group.id, "did not wake within 60 s").await;
    assert!(message.contains("unknown"), "{message}");
    assert_eq!(calls_of(&fake, "task_work"), 0);
    assert_eq!(tasks_store::teardown(group.id).await.unwrap(), None);

    // Repeating the cancel starts no wake and keeps the explanation.
    for _ in 0..2 {
        let refused = lifecycle::close(
            &fake.host(),
            group.id,
            lifecycle::End::Cancel,
            teardown::Check::Work,
        )
        .await
        .unwrap_err();
        assert_eq!(refused.code, teardown::HELD);
        assert_eq!(refused.message, message);
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(calls_of(&fake, "instance_wake"), 1);
    assert!(!tasks_store::wake_requested(group.id).await.unwrap());
    held(&fake, group.id, "did not wake within 60 s").await;

    // The operator may still force it.
    lifecycle::close(
        &fake.host(),
        group.id,
        lifecycle::End::Cancel,
        teardown::Check::Skip,
    )
    .await
    .unwrap();
    assert_eq!(calls_of(&fake, "instance_wake"), 1);
    ended(group.id, TaskStatus::Cancelled).await;
}

#[laravel::test(app = app)]
async fn task_teardown_safety_a_spent_safety_wake_is_never_spent_again(_app: Application) {
    let (group, fake) = waiting("asleep").await;
    // The safety wake for task:cancel ran before, and the task instance parked again since.
    assert!(
        tasks_store::request_safety_wake(group.id, "cancel", Utc::now())
            .await
            .unwrap()
    );
    tasks_store::clear_wake(group.id).await.unwrap();
    tasks_store::clear_teardown(group.id).await.unwrap();
    assert!(
        !tasks_store::request_safety_wake(group.id, "cancel", Utc::now())
            .await
            .unwrap()
    );
    let refused = lifecycle::close(
        &fake.host(),
        group.id,
        lifecycle::End::Cancel,
        teardown::Check::Work,
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code, teardown::HELD);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(calls_of(&fake, "instance_wake"), 0);
    held(
        &fake,
        group.id,
        "safety wake task:cancel may use already ran",
    )
    .await;
}

#[laravel::test(app = app)]
async fn task_teardown_safety_busy_merge_starts_completion_only_after_wake(_app: Application) {
    let (group, fake) = waiting("awake").await;
    merge(group.id).await;
    *fake.sleeping.lock().unwrap() = true;
    crate::merged::run_for_test(group.id).await.unwrap();
    woken(&fake).await;
    assert_eq!(completions(&fake), [OperationStatus::Succeeded]);
    assert_eq!(calls_of(&fake, "instance_wake"), 1);
    assert_eq!(calls_of(&fake, "task_work"), 1);
    assert_eq!(calls_of(&fake, "instance_destroy"), 1);
    ended(group.id, TaskStatus::Completed).await;
}

/// Queue a safety wake while the Mac needed for teardown is offline.
async fn pending_completion() -> (i64, Arc<Fake>) {
    let (group, fake) = waiting("asleep").await;
    merge(group.id).await;
    mac_vm(&fake, group.id).await;
    teardown_steps().await;
    *fake.node_offline.lock().unwrap() = true;
    crate::merged::run_for_test(group.id).await.unwrap();
    assert!(
        completions(&fake).is_empty(),
        "a safety wake must precede completion"
    );
    wake::settled_claims().await;
    assert_eq!(
        tasks_store::teardown(group.id).await.unwrap().as_deref(),
        Some("complete")
    );
    assert_eq!(calls_of(&fake, "instance_wake"), 0);
    assert!(wake::running(&*fake, group.id).await.unwrap().is_none());
    assert_eq!(
        wake_operations(&fake),
        1,
        "the offline Mac refused admission"
    );
    (group.id, fake)
}

async fn free_slot(fake: &Arc<Fake>) {
    *fake.node_offline.lock().unwrap() = false;
    wake::drain_mac(&fake.host()).await.unwrap();
    wake::settled_claims().await;
    assert_eq!(
        wake_operations(fake),
        2,
        "one refused admission and one admitted wake"
    );
}

fn completions(fake: &Fake) -> Vec<OperationStatus> {
    fake.operations
        .lock()
        .unwrap()
        .iter()
        .filter(|run| run.facts.kind == crate::merged::KIND)
        .map(|run| run.facts.status)
        .collect()
}

#[laravel::test(app = app)]
async fn task_teardown_safety_repeated_merges_wait_for_one_completion(_app: Application) {
    let (task, fake) = pending_completion().await;
    crate::merged::run_for_test(task).await.unwrap();
    assert_eq!(completions(&fake), []);

    let gate = Arc::new(tokio::sync::Notify::new());
    *fake.gate.lock().unwrap() = Some(Arc::clone(&gate));
    free_slot(&fake).await;
    for _ in 0..4 {
        crate::merged::run_for_test(task).await.unwrap();
    }
    assert_eq!(completions(&fake), []);
    assert_eq!(calls_of(&fake, "task_work"), 0);
    assert_eq!(calls_of(&fake, "instance_destroy"), 0);

    // Explicit retries still report that the Instance is waking.
    let refused = lifecycle::close(
        &fake.host(),
        task,
        lifecycle::End::Complete,
        teardown::Check::Work,
    )
    .await
    .unwrap_err();
    assert_eq!((refused.status, refused.code), (409, teardown::WAKING));
    assert!(tasks::find(task).await.unwrap().attention.is_none());

    gate.notify_one();
    woken(&fake).await;
    assert_eq!(completions(&fake), [OperationStatus::Succeeded]);
    assert_eq!(calls_of(&fake, "instance_wake"), 1);
    assert_eq!(calls_of(&fake, "task_work"), 1);
    assert_eq!(calls_of(&fake, "instance_destroy"), 1);
    ended(task, TaskStatus::Completed).await;
}

#[laravel::test(app = app)]
async fn task_teardown_safety_failed_wake_allows_completion_once_awake(_app: Application) {
    let (task, fake) = pending_completion().await;
    *fake.wake_error.lock().unwrap() = Some("Node offline".into());
    free_slot(&fake).await;
    woken(&fake).await;
    held(&fake, task, "Node offline").await;
    assert_eq!(tasks_store::teardown(task).await.unwrap(), None);
    assert!(!tasks_store::wake_requested(task).await.unwrap());
    assert_eq!(calls_of(&fake, "task_work"), 0);

    // The operator woke the Instance. A later delivery can now finish without another safety wake.
    *fake.power.lock().unwrap() = "awake";
    crate::merged::run_for_test(task).await.unwrap();
    let (id, kind, _) = fake.operation_inputs().pop().unwrap();
    assert_eq!(kind, crate::merged::KIND);
    assert_eq!(
        fake.settle(id).await.unwrap().status,
        OperationStatus::Succeeded
    );
    assert_eq!(calls_of(&fake, "instance_wake"), 1);
    assert_eq!(calls_of(&fake, "task_work"), 1);
    ended(task, TaskStatus::Completed).await;
}

#[laravel::test(app = app)]
async fn task_teardown_safety_resumed_completion_keeps_unsaved_work(_app: Application) {
    let (task, fake) = pending_completion().await;
    *fake.work_failure.lock().unwrap() = Some(not_ready());
    *fake.work_reply.lock().unwrap() = Some(Ok(conn_server_work(
        "dirty",
        &[checkout_row(WORKSPACE, &["wip.rs"], 0, 0)],
    )));
    free_slot(&fake).await;
    woken(&fake).await;
    held(&fake, task, "wip.rs").await;
    assert_eq!(calls_of(&fake, "task_work"), 2);
    assert_eq!(tasks_store::teardown(task).await.unwrap(), None);
}

fn not_ready() -> Refusal {
    Refusal::new(502, "conn.unavailable", "could not run")
}

#[laravel::test(app = app)]
async fn task_teardown_safety_read_after_wake_retries_until_guest_ready(_app: Application) {
    let (group, fake) = waiting("asleep").await;
    let task = group.id;
    *fake.work_failure.lock().unwrap() = Some(not_ready());
    let error = lifecycle::close(
        &fake.host(),
        task,
        lifecycle::End::Cancel,
        teardown::Check::Work,
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, teardown::WAKING);
    woken(&fake).await;
    assert_eq!(calls_of(&fake, "task_work"), 2);
    ended(task, TaskStatus::Cancelled).await;
    assert!(tasks::find(task).await.unwrap().attention.is_none());
}

#[laravel::test(app = app)]
async fn task_teardown_safety_read_after_wake_that_keeps_failing_holds_unsaved_work(
    _app: Application,
) {
    let (task, fake) = pending_completion().await;
    let synthetic = "a1".repeat(32);
    *fake.work_reply.lock().unwrap() = Some(Err(Refusal::new(
        502,
        "conn.unavailable",
        format!("could not run {synthetic}"),
    )));
    free_slot(&fake).await;
    woken(&fake).await;
    assert!(calls_of(&fake, "task_work") > 1);
    let message = held(&fake, task, "could not run").await;
    assert!(!message.contains(&synthetic));
    assert!(message.contains(orbit_redact::REDACTED));
}
