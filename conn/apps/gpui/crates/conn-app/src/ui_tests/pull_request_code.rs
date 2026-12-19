//! `openPullRequestCode`: a bridged panel opens one revision-bound pull request file in the
//! native Diff panel, read from the sending panel's own Station environment with no workspace,
//! and Back returns to the caller's panel, pull request, file and scroll position.

use std::cell::RefCell;
use std::rc::Rc;

use conn_contract::{PullRequestDiffFileContentsInput, ReviewDiffFileContentsResult};
use conn_panel_browser::web_host_bridge::{HostPanelAction, validate_host_action};
use conn_panel_diff::{PullRequestContentsLoader, PullRequestDiffError};
use conn_state::{PanelOwner, RightPanelTab};
use futures::channel::oneshot;
use gpui_kit::{AnyWindowHandle, Entity, TestAppContext};
use serde_json::{Value, json};

use super::{kitchen_sink_shell, linked_environments::pull_request_addon, mount_app, render_twice};
use crate::app::ConnApp;
use crate::panels::{PullRequestCodeRefusal, RightPanel};

type Reply = Result<ReviewDiffFileContentsResult, PullRequestDiffError>;

/// A Station the test answers by hand, recording every contents request.
#[derive(Default)]
struct FakeStation {
    requests: RefCell<Vec<PullRequestDiffFileContentsInput>>,
    replies: RefCell<Vec<Option<oneshot::Sender<Reply>>>>,
}

impl FakeStation {
    fn loader(self: &Rc<Self>) -> PullRequestContentsLoader {
        let station = Rc::clone(self);
        PullRequestContentsLoader::new(move |input| {
            station.requests.borrow_mut().push(input);
            let (tx, rx) = oneshot::channel();
            station.replies.borrow_mut().push(Some(tx));
            Box::pin(async move {
                rx.await
                    .unwrap_or_else(|_| Err(PullRequestDiffError::Failed("dropped".into())))
            })
        })
    }

    fn answer(&self, index: usize, reply: Reply) {
        let tx = self.replies.borrow_mut()[index]
            .take()
            .expect("each request is answered once");
        let _ = tx.send(reply);
    }

    fn count(&self) -> usize {
        self.requests.borrow().len()
    }

    fn request(&self, index: usize) -> PullRequestDiffFileContentsInput {
        self.requests.borrow()[index].clone()
    }
}

fn contents(old: &str, new: &str) -> Reply {
    Ok(ReviewDiffFileContentsResult {
        old_contents: old.to_owned(),
        new_contents: new.to_owned(),
    })
}

struct Fixture {
    window: AnyWindowHandle,
    app: Entity<ConnApp>,
    panel: Entity<RightPanel>,
    station: Rc<FakeStation>,
    environment: String,
    _pr_dir: tempfile::TempDir,
}

/// The kitchen-sink app on `thread-selected`, its Pull requests panel registered, and its
/// panels reading pull request contents from a [`FakeStation`].
fn fixture(cx: &mut TestAppContext) -> Fixture {
    fixture_with_shell(cx, kitchen_sink_shell())
}

/// [`fixture`] on `shell`.
fn fixture_with_shell(cx: &mut TestAppContext, shell: conn_state::ShellState) -> Fixture {
    let (window, app) = mount_app(cx);
    let pr_dir = tempfile::TempDir::new().expect("tempdir for pr addon");
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(shell, cx);
            app.set_panel_addons_for_test(vec![pull_request_addon(pr_dir.path())], cx);
            app.learn_primary_environment_for_test("nick", cx);
            app.select_thread("thread-selected", cx);
        });
    });
    render_twice(cx, window);
    let panel = cx.read(|cx| app.read(cx).right_panel_for_test().clone());
    let station = Rc::new(FakeStation::default());
    let environment = cx.read(|cx| {
        panel
            .read(cx)
            .owner_for_test()
            .expect("the shown thread owns the panels")
            .environment
            .clone()
    });
    cx.update(|cx| {
        panel.update(cx, |panel, _| {
            panel.set_pull_request_loader_for_test(Some(station.loader()));
        });
    });
    Fixture {
        window,
        app,
        panel,
        station,
        environment,
        _pr_dir: pr_dir,
    }
}

/// The canonical `openPullRequestCode` body a PR panel sends.
fn body(environment: &str) -> Value {
    json!({
        "action": "openPullRequestCode",
        "environmentId": environment,
        "projectId": "proj-station",
        "host": "github.com",
        "expectedAccountId": "acct-1",
        "repository": "nckrtl/conn",
        "number": 715,
        "baseSha": "1".repeat(40),
        "headSha": "2".repeat(40),
        "file": { "changeType": "change", "oldPath": "src/lib.rs", "newPath": "src/lib.rs" },
        "line": 3,
        "scrollTop": 640,
    })
}

/// Decodes and checks `body` as `POST /conn/host-action` does.
fn decode(body: Value) -> HostPanelAction {
    let action: HostPanelAction = serde_json::from_value(body).expect("the bridge decodes it");
    let capabilities = ["api.send".to_owned()].into_iter().collect();
    validate_host_action(&capabilities, &action).expect("the bridge accepts it");
    action
}

fn target(action: &HostPanelAction) -> &conn_panel_browser::web_host_bridge::PullRequestCodeTarget {
    let HostPanelAction::OpenPullRequestCode(target) = action else {
        panic!("not openPullRequestCode: {action:?}");
    };
    target
}

/// Sends `action` from the shown thread's panel.
fn dispatch(cx: &mut TestAppContext, f: &Fixture, action: &HostPanelAction) {
    cx.update(|cx| {
        f.panel.update(cx, |panel, cx| {
            panel.dispatch_host_action_for_test(action, cx)
        });
    });
    cx.run_until_parked();
}

fn open(
    cx: &mut TestAppContext,
    f: &Fixture,
    sender: Option<PanelOwner>,
    action: &HostPanelAction,
) -> Result<(), PullRequestCodeRefusal> {
    let result = cx.update(|cx| {
        f.panel.update(cx, |panel, cx| {
            panel.open_pull_request_code(sender, target(action), cx)
        })
    });
    cx.run_until_parked();
    result
}

type Summary = Option<Result<Vec<(String, usize, usize)>, String>>;

fn diff_summary(cx: &mut TestAppContext, f: &Fixture) -> Summary {
    cx.read(|cx| {
        f.panel
            .read(cx)
            .diff_for_test()
            .and_then(|diff| diff.read(cx).load_summary())
    })
}

fn shown_pull_request(cx: &mut TestAppContext, f: &Fixture) -> Option<(String, i64, String)> {
    cx.read(|cx| {
        let diff = f.panel.read(cx).diff_for_test()?;
        let diff = diff.read(cx);
        let source = diff.pull_request_source()?;
        Some((
            source.repository.clone(),
            source.number,
            source.head_sha.clone(),
        ))
    })
}

fn tab(cx: &mut TestAppContext, f: &Fixture) -> RightPanelTab {
    cx.read(|cx| f.panel.read(cx).tab())
}

fn back(cx: &mut TestAppContext, f: &Fixture) {
    cx.update(|cx| {
        f.panel
            .update(cx, |panel, cx| panel.pull_request_code_back(cx))
    });
    cx.run_until_parked();
}

#[gpui_kit::test]
fn open_pull_request_code_opens_native_diff_without_workspace_and_restores_back(
    cx: &mut TestAppContext,
) {
    let f = fixture(cx);
    // The caller is the Pull requests tab, which has not mounted its page yet.
    cx.update(|cx| {
        f.panel.update(cx, |panel, cx| {
            panel.set_tab(RightPanelTab::PullRequests, cx)
        });
    });
    assert!(cx.read(|cx| !f.panel.read(cx).diff_mounted_for_test()));

    dispatch(cx, &f, &decode(body(&f.environment)));

    // Diff opens on the pull request file, read with the request's own identity.
    assert_eq!(tab(cx, &f), RightPanelTab::Diff);
    cx.read(|cx| {
        assert_eq!(f.app.read(cx).layout().right_panel_tab, RightPanelTab::Diff);
    });
    assert_eq!(f.station.count(), 1);
    let request = f.station.request(0);
    assert_eq!(request.project_id, "proj-station");
    // The shown thread's project (`proj-parity`) is never substituted.
    assert_ne!(request.project_id, "proj-parity");
    assert_eq!(request.host.as_deref(), Some("github.com"));
    assert_eq!(request.expected_account_id.as_deref(), Some("acct-1"));
    assert_eq!(
        (request.repository.as_str(), request.number),
        ("nckrtl/conn", 715)
    );
    assert_eq!(request.base_sha.as_deref(), Some("1".repeat(40).as_str()));
    assert_eq!(request.head_sha.as_deref(), Some("2".repeat(40).as_str()));
    assert_eq!(request.allow_stale, Some(false));

    f.station.answer(0, contents("a\nb\nold\n", "a\nb\nnew\n"));
    cx.run_until_parked();
    assert_eq!(
        diff_summary(cx, &f),
        Some(Ok(vec![("src/lib.rs".to_owned(), 1, 1)]))
    );
    let focus = cx.read(|cx| f.panel.read(cx).diff_focus_state(cx));
    assert_eq!(focus.map(|(scope, _)| scope).as_deref(), Some("PR #715"));
    // Showing it opened no browser, terminal session or anything else that provisions.
    assert!(crate::panels::external_opens::take().is_empty());

    // The window draws the native diff with a Back strip.
    render_twice(cx, f.window);

    // From the live page: Back only shows it again, so its own PR, file and scroll stay as they
    // were and nothing reloads it.
    dispatch(cx, &f, &decode(body(&f.environment)));
    assert_eq!(tab(cx, &f), RightPanelTab::Diff);
    back(cx, &f);
    assert_eq!(tab(cx, &f), RightPanelTab::PullRequests);
    assert_eq!(
        cx.read(|cx| f.panel.read(cx).pending_pr_command_args_for_test()),
        None
    );
    // Back with nothing open does nothing.
    back(cx, &f);
    assert_eq!(tab(cx, &f), RightPanelTab::PullRequests);
}

#[gpui_kit::test]
fn open_pull_request_code_opens_with_no_thread_or_workspace(cx: &mut TestAppContext) {
    let (_window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.learn_primary_environment_for_test("nick", cx);
        });
    });
    cx.run_until_parked();
    let panel = cx.read(|cx| app.read(cx).right_panel_for_test().clone());
    let owner = cx.read(|cx| panel.read(cx).owner_for_test().cloned());
    let station = Rc::new(FakeStation::default());
    cx.update(|cx| {
        panel.update(cx, |panel, cx| {
            // No project, workspace or thread for the panel, as on a fresh window.
            panel.set_context(None, None, None, None, None, cx);
            panel.set_environment("nick".to_owned(), cx);
            panel.set_pull_request_loader_for_test(Some(station.loader()));
            panel.set_tab(RightPanelTab::PullRequests, cx);
        });
    });
    let environment = owner.as_ref().map_or("nick", |o| o.environment.as_str());
    let action = decode(body(environment));
    cx.update(|cx| {
        panel.update(cx, |panel, cx| {
            panel
                .open_pull_request_code(owner.clone(), target(&action), cx)
                .expect("opens with no thread or workspace");
        });
    });
    cx.run_until_parked();
    assert_eq!(station.count(), 1);
    station.answer(0, contents("x\n", "y\n"));
    cx.run_until_parked();
    cx.read(|cx| {
        let panel = panel.read(cx);
        assert_eq!(panel.tab(), RightPanelTab::Diff);
        let diff = panel.diff_for_test().expect("mounted");
        assert_eq!(
            diff.read(cx).load_summary(),
            Some(Ok(vec![("src/lib.rs".to_owned(), 1, 1)]))
        );
    });
}

/// The Pull requests page reads `environmentId` from its context to build `openPullRequestCode`,
/// so the context names exactly the environment the host accepts, and a request built from it
/// opens while another environment is still refused.
#[gpui_kit::test]
fn open_pull_request_code_accepts_the_environment_the_page_context_names(cx: &mut TestAppContext) {
    let f = fixture(cx);
    // The app shows the tab, which mounts the Pull requests page.
    cx.update(|cx| {
        f.app.update(cx, |app, cx| {
            app.select_right_panel_tab(RightPanelTab::PullRequests, cx)
        });
    });
    render_twice(cx, f.window);
    let host = cx
        .read(|cx| {
            f.panel
                .read(cx)
                .addon_host_for_test(crate::panels::addons::PULL_REQUEST_ADDON_ID)
        })
        .expect("the Pull requests page is mounted");
    let context = cx.read(|cx| host.read(cx).context_for_test().clone());
    let environment = context
        .environment_id
        .clone()
        .expect("the page knows its environment");
    assert_eq!(environment, f.environment);
    let page_context = serde_json::to_value(&context).expect("context serializes");
    assert_eq!(page_context["environmentId"], json!(f.environment));

    assert_eq!(
        open(cx, &f, None, &decode(body("some-other-station"))),
        Err(PullRequestCodeRefusal::EnvironmentMismatch)
    );
    assert_eq!(f.station.count(), 0);
    open(cx, &f, None, &decode(body(&environment))).expect("its own environment opens");
    assert_eq!(f.station.count(), 1);
    assert_eq!(tab(cx, &f), RightPanelTab::Diff);
}

#[gpui_kit::test]
fn open_pull_request_code_rejects_stale_and_unauthorized_requests(cx: &mut TestAppContext) {
    let f = fixture(cx);
    cx.update(|cx| {
        f.panel.update(cx, |panel, cx| {
            panel.set_tab(RightPanelTab::PullRequests, cx)
        });
    });
    let action = decode(body(&f.environment));

    // The bridge refuses an abbreviated or partial pair before the host sees it.
    let capabilities = ["api.send".to_owned()].into_iter().collect();
    for edit in [
        (|b: &mut Value| b["headSha"] = json!("2222222")) as fn(&mut Value),
        |b| b["baseSha"] = json!(""),
    ] {
        let mut raw = body(&f.environment);
        edit(&mut raw);
        let decoded: HostPanelAction = serde_json::from_value(raw).expect("decodes");
        assert!(validate_host_action(&capabilities, &decoded).is_err());
        // The host re-checks it too.
        assert!(matches!(
            open(cx, &f, None, &decoded),
            Err(PullRequestCodeRefusal::Invalid(_))
        ));
    }

    // Another environment's pull request is never read through this panel's connection.
    assert_eq!(
        open(cx, &f, None, &decode(body("some-other-station"))),
        Err(PullRequestCodeRefusal::EnvironmentMismatch)
    );
    // A parked panel of a thread that is not on screen may not take over the Diff.
    let parked = PanelOwner::new(f.environment.clone(), "thread-parked");
    assert_eq!(
        open(cx, &f, Some(parked.clone()), &action),
        Err(PullRequestCodeRefusal::NotShown)
    );
    cx.update(|cx| {
        f.panel.update(cx, |panel, cx| {
            panel.dispatch_host_action_from_for_test(Some(parked), &action, cx)
        });
    });
    // With the environment disconnected nothing is read.
    cx.update(|cx| {
        f.panel
            .update(cx, |panel, _| panel.set_pull_request_loader_for_test(None))
    });
    assert_eq!(
        open(cx, &f, None, &action),
        Err(PullRequestCodeRefusal::NotConnected)
    );
    assert_eq!(f.station.count(), 0, "nothing refused was read");
    assert_eq!(
        tab(cx, &f),
        RightPanelTab::PullRequests,
        "the caller stays on screen"
    );
    assert_eq!(shown_pull_request(cx, &f), None);
    cx.update(|cx| {
        f.panel.update(cx, |panel, _| {
            panel.set_pull_request_loader_for_test(Some(f.station.loader()))
        });
    });

    // A newer request before the first reply: the older reply is dropped.
    let first = action;
    let newer = decode({
        let mut raw = body(&f.environment);
        raw["headSha"] = json!("3".repeat(40));
        raw
    });
    dispatch(cx, &f, &first);
    dispatch(cx, &f, &newer);
    assert_eq!(f.station.count(), 2);
    f.station.answer(1, contents("a\n", "newest\nline\n"));
    cx.run_until_parked();
    f.station.answer(0, contents("a\n", "stale\n"));
    cx.run_until_parked();
    assert_eq!(
        diff_summary(cx, &f),
        Some(Ok(vec![("src/lib.rs".to_owned(), 2, 1)])),
        "the newer revision shows"
    );
    assert_eq!(
        shown_pull_request(cx, &f),
        Some(("nckrtl/conn".to_owned(), 715, "3".repeat(40)))
    );
    // The second request kept the first caller to go back to.
    let saved = cx.read(|cx| {
        f.panel
            .read(cx)
            .pull_request_code_return_for_test()
            .cloned()
    });
    assert_eq!(saved.map(|s| s.tab), Some(RightPanelTab::PullRequests));

    // Station says the pull request moved past the bound pair: an error, never another revision.
    cx.update(|cx| {
        f.panel.update(cx, |panel, cx| {
            if let Some(diff) = panel.diff_for_test() {
                diff.update(cx, |diff, cx| diff.reload(cx));
            }
        });
    });
    f.station.answer(
        2,
        Err(PullRequestDiffError::RevisionChanged(
            "The pull request changed. Reload it first.".into(),
        )),
    );
    cx.run_until_parked();
    assert_eq!(
        diff_summary(cx, &f),
        Some(Err("The pull request changed. Reload it first.".to_owned()))
    );
    assert_eq!(
        f.station.request(2).head_sha.as_deref(),
        Some("3".repeat(40).as_str())
    );

    // Station refuses the environment or account.
    dispatch(cx, &f, &first);
    let denied = PullRequestDiffError::from_client(&conn_client::ClientError::Rpc(json!([{
        "_tag": "Fail",
        "error": {
            "_tag": "EnvironmentAuthorizationError",
            "message": "This environment may not read pull requests.",
            "requiredScope": "read",
        },
    }])));
    f.station.answer(3, Err(denied));
    cx.run_until_parked();
    let summary = diff_summary(cx, &f);
    assert!(
        matches!(&summary, Some(Err(err)) if err.starts_with("Access denied.")),
        "{summary:?}"
    );

    // Showing another thread drops the pull request: it was read for the caller's environment.
    cx.update(|cx| {
        f.app
            .update(cx, |app, cx| app.select_thread("thread-pinned", cx));
    });
    cx.run_until_parked();
    assert_eq!(
        cx.read(|cx| f.panel.read(cx).owner_for_test().map(|o| o.thread.clone())),
        Some("thread-pinned".to_owned())
    );
    assert_eq!(shown_pull_request(cx, &f), None);
    assert!(cx.read(|cx| {
        f.panel
            .read(cx)
            .pull_request_code_return_for_test()
            .is_none()
    }));
}

#[gpui_kit::test]
fn open_pull_request_code_handles_removed_and_renamed_files(cx: &mut TestAppContext) {
    let f = fixture(cx);
    let with_file = |file: Value| {
        let mut raw = body(&f.environment);
        raw["file"] = file;
        decode(raw)
    };

    // A renamed and edited file keeps both paths.
    let renamed = with_file(json!({
        "changeType": "rename-changed", "oldPath": "src/old.rs", "newPath": "src/new.rs",
    }));
    dispatch(cx, &f, &renamed);
    let request = f.station.request(0);
    assert_eq!(
        (request.old_path.as_str(), request.new_path.as_str()),
        ("src/old.rs", "src/new.rs")
    );
    f.station.answer(0, contents("keep\nold\n", "keep\nnew\n"));
    cx.run_until_parked();
    assert_eq!(
        diff_summary(cx, &f),
        Some(Ok(vec![("src/old.rs -> src/new.rs".to_owned(), 1, 1)]))
    );
    let saved = cx.read(|cx| {
        f.panel
            .read(cx)
            .pull_request_code_return_for_test()
            .cloned()
    });
    assert_eq!(
        saved
            .map(|s| s.target.file.selected_path().to_owned())
            .as_deref(),
        Some("src/new.rs"),
        "Back returns to the renamed file"
    );

    // A pure rename has no lines.
    dispatch(
        cx,
        &f,
        &with_file(json!({
            "changeType": "rename-pure", "oldPath": "a.rs", "newPath": "b.rs",
        })),
    );
    f.station.answer(1, contents("same\n", "same\n"));
    cx.run_until_parked();
    assert_eq!(
        diff_summary(cx, &f),
        Some(Ok(vec![("a.rs -> b.rs".to_owned(), 0, 0)]))
    );

    // A deleted file is all removals at its old path.
    dispatch(
        cx,
        &f,
        &with_file(json!({ "changeType": "deleted", "oldPath": "gone.rs" })),
    );
    assert_eq!(f.station.request(2).new_path, "");
    f.station.answer(2, contents("one\ntwo\n", ""));
    cx.run_until_parked();
    assert_eq!(
        diff_summary(cx, &f),
        Some(Ok(vec![("gone.rs".to_owned(), 0, 2)]))
    );

    // A file Station says is no longer part of the pull request.
    dispatch(
        cx,
        &f,
        &with_file(json!({ "changeType": "new", "newPath": "added.rs" })),
    );
    f.station.answer(
        3,
        Err(PullRequestDiffError::FileNotFound(
            "This file is not part of the change request.".into(),
        )),
    );
    cx.run_until_parked();
    assert_eq!(
        diff_summary(cx, &f),
        Some(Err(
            "This file is not part of the change request.".to_owned()
        ))
    );

    // A binary file shows as such without reading its bytes.
    dispatch(
        cx,
        &f,
        &with_file(json!({
            "changeType": "change", "oldPath": "logo.png", "newPath": "logo.png", "binary": true,
        })),
    );
    assert_eq!(f.station.count(), 4);
    assert_eq!(
        diff_summary(cx, &f),
        Some(Ok(vec![("logo.png".to_owned(), 0, 0)]))
    );

    // Paths that contradict the change never reach the host.
    let mut raw = body(&f.environment);
    raw["file"] = json!({ "changeType": "deleted", "oldPath": "a.rs", "newPath": "b.rs" });
    let contradictory: HostPanelAction = serde_json::from_value(raw).expect("decodes");
    let capabilities = ["api.send".to_owned()].into_iter().collect();
    assert!(validate_host_action(&capabilities, &contradictory).is_err());
    assert!(matches!(
        open(cx, &f, None, &contradictory),
        Err(PullRequestCodeRefusal::Invalid(_))
    ));
    assert_eq!(f.station.count(), 4);
}

/// Review threads the test serves from the same environment, recording every write.
#[derive(Default)]
struct FakeThreads {
    calls: RefCell<Vec<&'static str>>,
    replies: RefCell<Vec<conn_contract::PullRequestThreadReplyInput>>,
    replied: std::cell::Cell<bool>,
}

struct ThreadsStation(Rc<FakeThreads>);

fn review_thread(comments: usize) -> conn_contract::PullRequestReviewThread {
    conn_contract::PullRequestReviewThread {
        id: "thread-1".to_owned(),
        path: "src/lib.rs".to_owned(),
        line: Some(3),
        side: conn_contract::PullRequestDiffSide::Right,
        is_resolved: false,
        is_outdated: false,
        comments: (0..comments)
            .map(|n| conn_contract::PullRequestThreadComment {
                id: format!("c{n}"),
                author: None,
                body: format!("comment {n}"),
                created_at: "2026-12-01T00:00:00Z".to_owned(),
                edited_at: None,
                url: None,
                review_url: None,
                reactions: None,
                can_edit: None,
            })
            .collect(),
        comment_count: Some(i64::try_from(comments).expect("small")),
        next_comments_cursor: None,
        can_resolve: Some(true),
    }
}

impl conn_panel_diff::PullRequestThreadsStation for ThreadsStation {
    fn revision(
        &self,
        _input: conn_contract::PullRequestRef,
    ) -> conn_panel_diff::review_threads::ReviewThreadFuture<
        conn_panel_diff::review_threads::CurrentRevision,
    > {
        self.0.calls.borrow_mut().push("detail");
        Box::pin(async {
            Ok(conn_panel_diff::review_threads::CurrentRevision {
                base_sha: Some("1".repeat(40)),
                head_sha: Some("2".repeat(40)),
            })
        })
    }

    fn activity(
        &self,
        input: conn_contract::PullRequestRef,
    ) -> conn_panel_diff::review_threads::ReviewThreadFuture<conn_contract::PullRequestActivity>
    {
        assert_eq!(input.project_id, "proj-station");
        assert_eq!(input.expected_account_id.as_deref(), Some("acct-1"));
        self.0.calls.borrow_mut().push("activity");
        let comments = if self.0.replied.get() { 2 } else { 1 };
        Box::pin(async move {
            Ok(conn_contract::PullRequestActivity {
                author: None,
                reviewers: None,
                comments: Vec::new(),
                comment_count: 0,
                comments_truncated: false,
                review_threads_truncated: Some(false),
                review_threads: vec![review_thread(comments)],
                overview_threads: None,
                commits: Vec::new(),
                reactions: None,
            })
        })
    }

    fn thread_comments(
        &self,
        _input: conn_contract::PullRequestThreadCommentsInput,
    ) -> conn_panel_diff::review_threads::ReviewThreadFuture<
        conn_contract::PullRequestThreadCommentsResult,
    > {
        Box::pin(async { Err(conn_panel_diff::ReviewThreadError::NoMoreComments) })
    }

    fn reply_to_thread(
        &self,
        input: conn_contract::PullRequestThreadReplyInput,
    ) -> conn_panel_diff::review_threads::ReviewThreadFuture<()> {
        self.0.calls.borrow_mut().push("replyToThread");
        self.0.replies.borrow_mut().push(input);
        self.0.replied.set(true);
        Box::pin(async { Ok(()) })
    }

    fn set_thread_resolution(
        &self,
        _input: conn_contract::PullRequestThreadResolutionInput,
    ) -> conn_panel_diff::review_threads::ReviewThreadFuture<()> {
        Box::pin(async { Ok(()) })
    }
}

#[gpui_kit::test]
fn open_pull_request_code_shows_review_threads_replies_and_back_still_returns(
    cx: &mut TestAppContext,
) {
    let f = fixture(cx);
    let threads = Rc::new(FakeThreads::default());
    cx.update(|cx| {
        f.panel.update(cx, |panel, cx| {
            panel.set_pull_request_threads_for_test(
                conn_panel_diff::PullRequestThreadsLoader::new(ThreadsStation(Rc::clone(&threads))),
            );
            panel.set_tab(RightPanelTab::PullRequests, cx);
        });
    });
    dispatch(cx, &f, &decode(body(&f.environment)));
    assert_eq!(tab(cx, &f), RightPanelTab::Diff);
    assert!(
        threads.calls.borrow().is_empty(),
        "threads load only after the pinned diff"
    );
    f.station.answer(0, contents("a\nb\nold\n", "a\nb\nnew\n"));
    cx.run_until_parked();

    let diff = cx
        .read(|cx| f.panel.read(cx).diff_for_test())
        .expect("diff mounted");
    let rows = cx.read(|cx| diff.read(cx).review_rows_for_test());
    let at = rows
        .iter()
        .position(|row| row == "T thread-1")
        .unwrap_or_else(|| panic!("the thread sits on its line: {rows:?}"));
    // New line 3 is the added line, row 3 of the only hunk.
    assert_eq!(rows[at - 1], "L 0:3");
    render_twice(cx, f.window);

    cx.update(|cx| {
        diff.update(cx, |diff, cx| {
            diff.set_review_reply_draft("thread-1", "Thanks", cx);
            diff.submit_review_reply("thread-1", cx)
                .expect("the reply starts");
        });
    });
    cx.run_until_parked();
    let sent = threads.replies.borrow()[0].clone();
    assert_eq!(sent.allow_stale, Some(false));
    assert_eq!(sent.expected_account_id.as_deref(), Some("acct-1"));
    assert_eq!(sent.project_id, "proj-station");
    cx.read(|cx| {
        let review = diff.read(cx).review_threads().expect("review threads");
        let thread = review
            .layout()
            .and_then(|layout| layout.thread("thread-1"))
            .expect("refreshed thread");
        assert_eq!(thread.comments.len(), 2, "the refresh shows the reply");
        assert_eq!(review.draft("thread-1"), "");
    });
    render_twice(cx, f.window);

    back(cx, &f);
    assert_eq!(tab(cx, &f), RightPanelTab::PullRequests);
    cx.read(|cx| {
        let diff = diff.read(cx);
        assert!(diff.pull_request_source().is_none());
        assert!(diff.review_threads().is_none(), "Back drops the threads");
    });
}

/// The kitchen-sink shell with the shown thread's project (`proj-parity`) cloned from
/// `canonical_key`, or bound to no repository.
fn shell_bound_to(canonical_key: Option<&str>) -> conn_state::ShellState {
    let mut shell = kitchen_sink_shell();
    let identity = canonical_key.map(|key| {
        serde_json::from_value::<conn_contract::RepositoryIdentity>(json!({
            "canonicalKey": key,
            "locator": {
                "source": "git-remote",
                "remoteName": "origin",
                "remoteUrl": format!("https://{key}.git"),
            },
        }))
        .expect("a repository identity")
    });
    for project in shell.projects.iter_mut().filter(|p| p.id == "proj-parity") {
        project.repository_identity = Some(identity.clone());
    }
    shell
}

/// A Station definition lookup that records each request and answers with one target, as
/// `conn-client` hands over a verified answer.
fn verified_definitions(
    requests: &Rc<RefCell<Vec<(conn_contract::source::DefinitionRequest, bool)>>>,
) -> conn_panel_diff::PullRequestDefinitionLookup {
    let requests = Rc::clone(requests);
    conn_panel_diff::PullRequestDefinitionLookup::new(move |request, hover| {
        requests.borrow_mut().push((request, hover));
        Box::pin(async {
            Ok(vec![conn_contract::source::DefinitionTarget {
                path: "app/Models/User.php".to_owned(),
                lines: conn_contract::source::SourceLines {
                    start_line: 9,
                    end_line: 40,
                },
            }])
        })
    })
}

/// A PHP pull request file whose added line 2 starts with `User`.
fn open_php_file(cx: &mut TestAppContext, f: &Fixture) {
    cx.update(|cx| {
        f.panel.update(cx, |panel, cx| {
            panel.set_tab(RightPanelTab::PullRequests, cx)
        });
    });
    let mut raw = body(&f.environment);
    raw["file"] = json!({
        "changeType": "change",
        "oldPath": "app/Http/Controller.php",
        "newPath": "app/Http/Controller.php",
    });
    dispatch(cx, f, &decode(raw));
    let index = f.station.count() - 1;
    f.station.answer(
        index,
        contents(
            "Base::keep();\nUser::old();\n",
            "Base::keep();\nUser::find();\n",
        ),
    );
    cx.run_until_parked();
    render_twice(cx, f.window);
}

/// Cmd-clicks the first character of the added line in the unified pull request diff.
fn cmd_click_added_line(cx: &mut TestAppContext, f: &Fixture) {
    use gpui_kit::AppContext as _;
    use gpui_kit::test::{ClickOptions, TestWindowExt as _};
    cx.update_window(f.window, |_, window, cx| {
        let options = ClickOptions::new()
            .with_offset(gpui_kit::point(gpui_kit::px(1.0), gpui_kit::px(5.0)))
            .with_modifiers(gpui_kit::Modifiers::secondary_key(cx));
        window.click_with_options("diff-code.0.0.2.right", options, cx);
    })
    .expect("click");
    cx.run_until_parked();
}

fn active_surface(cx: &mut TestAppContext, f: &Fixture) -> Option<conn_state::PanelSurface> {
    cx.read(|cx| f.app.read(cx).right_panel_tabs().active().cloned())
}

#[gpui_kit::test]
fn open_pull_request_code_cmd_click_opens_the_definition_in_files_and_back_returns(
    cx: &mut TestAppContext,
) {
    let f = fixture_with_shell(cx, shell_bound_to(Some("github.com/nckrtl/conn")));
    let requests = Rc::new(RefCell::new(Vec::new()));
    cx.update(|cx| {
        f.panel.update(cx, |panel, _| {
            panel.set_pull_request_definitions_for_test(verified_definitions(&requests));
        });
    });
    open_php_file(cx, &f);
    assert_eq!(tab(cx, &f), RightPanelTab::Diff);

    cmd_click_added_line(cx, &f);
    let sent = requests.borrow().clone();
    assert_eq!(sent.len(), 1, "one lookup: {sent:?}");
    let (request, hover) = &sent[0];
    assert!(!*hover);
    // The shown thread, bound to the pull request's repository, at the head commit.
    assert_eq!(request.thread_id, "thread-selected");
    assert_eq!(request.query.path, "app/Http/Controller.php");
    assert_eq!((request.query.line, request.query.column), (2, 1));
    assert_eq!(
        request.query.expected_line.as_deref(),
        Some("User::find();")
    );
    assert_eq!(
        request.expected_head_sha.as_deref(),
        Some("2".repeat(40).as_str())
    );

    // Native Files shows the definition.
    assert_eq!(
        active_surface(cx, &f),
        Some(conn_state::PanelSurface::File(
            "app/Models/User.php".to_owned()
        ))
    );
    // Nothing was provisioned to get there.
    assert!(crate::panels::external_opens::take().is_empty());

    // The pull request file and its Back stay: Diff shows it again, and Back returns to the
    // Pull requests panel.
    cx.update(|cx| {
        f.app.update(cx, |app, cx| {
            app.select_right_panel_tab(RightPanelTab::Diff, cx);
        });
    });
    cx.run_until_parked();
    assert_eq!(tab(cx, &f), RightPanelTab::Diff);
    assert_eq!(
        shown_pull_request(cx, &f).map(|(repo, number, _)| (repo, number)),
        Some(("nckrtl/conn".to_owned(), 715))
    );
    back(cx, &f);
    assert_eq!(tab(cx, &f), RightPanelTab::PullRequests);
}

#[gpui_kit::test]
fn open_pull_request_code_definitions_need_the_shown_thread_bound_to_the_repository(
    cx: &mut TestAppContext,
) {
    for key in [None, Some("github.com/nckrtl/other")] {
        let f = fixture_with_shell(cx, shell_bound_to(key));
        let requests = Rc::new(RefCell::new(Vec::new()));
        cx.update(|cx| {
            f.panel.update(cx, |panel, _| {
                panel.set_pull_request_definitions_for_test(verified_definitions(&requests));
            });
        });
        open_php_file(cx, &f);
        cmd_click_added_line(cx, &f);
        assert!(requests.borrow().is_empty(), "no thread to ask for {key:?}");
        assert_eq!(tab(cx, &f), RightPanelTab::Diff, "nothing navigates");
    }
}

#[gpui_kit::test]
fn open_pull_request_code_ignores_a_definition_from_another_thread(cx: &mut TestAppContext) {
    let f = fixture_with_shell(cx, shell_bound_to(Some("github.com/nckrtl/conn")));
    open_php_file(cx, &f);
    let diff = cx.read(|cx| f.panel.read(cx).diff_for_test().expect("mounted"));
    cx.update(|cx| {
        diff.update(cx, |_, cx| {
            cx.emit(conn_panel_diff::DiffPanelEvent::Definition {
                thread_id: "thread-other".to_owned(),
                location: conn_contract::source::SourceLocation {
                    path: "app/Models/User.php".to_owned(),
                    lines: None,
                },
            });
        });
    });
    cx.run_until_parked();
    assert_eq!(
        tab(cx, &f),
        RightPanelTab::Diff,
        "Files never opens another checkout"
    );

    // The same answer from the shown thread opens.
    cx.update(|cx| {
        diff.update(cx, |_, cx| {
            cx.emit(conn_panel_diff::DiffPanelEvent::Definition {
                thread_id: "thread-selected".to_owned(),
                location: conn_contract::source::SourceLocation {
                    path: "app/Models/User.php".to_owned(),
                    lines: None,
                },
            });
        });
    });
    cx.run_until_parked();
    assert_eq!(
        active_surface(cx, &f),
        Some(conn_state::PanelSurface::File(
            "app/Models/User.php".to_owned()
        ))
    );
}
