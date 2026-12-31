//! `openPullRequestCode`: a bridged panel opens one revision-bound pull request file in the
//! native Diff panel, read from the sending panel's own Conn Server environment with no workspace,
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

use super::mission_control_pr::{document, locked, script_pages};
use super::{
    kitchen_sink_shell, linked_environments::mission_control_addon, mount_app, render_twice,
};
use crate::app::ConnMacApp;
use crate::panels::{PullRequestCodeRefusal, RightPanel};

/// The tab pull requests open in.
fn mission_control() -> RightPanelTab {
    RightPanelTab::Addon(conn_state::MISSION_CONTROL_ADDON_ID.to_owned())
}

type Reply = Result<ReviewDiffFileContentsResult, PullRequestDiffError>;

/// A Conn Server the test answers by hand, recording every contents request.
#[derive(Default)]
struct FakeConnServer {
    requests: RefCell<Vec<PullRequestDiffFileContentsInput>>,
    replies: RefCell<Vec<Option<oneshot::Sender<Reply>>>>,
}

impl FakeConnServer {
    fn loader(self: &Rc<Self>) -> PullRequestContentsLoader {
        let conn_server = Rc::clone(self);
        PullRequestContentsLoader::new(move |input| {
            conn_server.requests.borrow_mut().push(input);
            let (tx, rx) = oneshot::channel();
            conn_server.replies.borrow_mut().push(Some(tx));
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
    app: Entity<ConnMacApp>,
    panel: Entity<RightPanel>,
    conn_server: Rc<FakeConnServer>,
    environment: String,
    _pr_dir: tempfile::TempDir,
}

/// The kitchen-sink app on `thread-selected`, its Mission Control panel registered, and its
/// panels reading pull request contents from a [`FakeConnServer`].
fn fixture(cx: &mut TestAppContext) -> Fixture {
    fixture_with_shell(cx, kitchen_sink_shell())
}

/// [`fixture`] on `shell`.
fn fixture_with_shell(cx: &mut TestAppContext, shell: conn_state::ShellState) -> Fixture {
    // Before any page mounts: a page keeps the document it was made with.
    script_pages(cx, true);
    let (window, app) = mount_app(cx);
    let pr_dir = tempfile::TempDir::new().expect("tempdir for pr addon");
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(shell, cx);
            app.set_panel_addons_for_test(vec![mission_control_addon(pr_dir.path())], cx);
            app.learn_primary_environment_for_test("nick", cx);
            app.select_thread("thread-selected", cx);
        });
    });
    render_twice(cx, window);
    let panel = cx.read(|cx| app.read(cx).right_panel_for_test().clone());
    let conn_server = Rc::new(FakeConnServer::default());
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
            panel.set_pull_request_loader_for_test(Some(conn_server.loader()));
        });
    });
    Fixture {
        window,
        app,
        panel,
        conn_server,
        environment,
        _pr_dir: pr_dir,
    }
}

/// The canonical `openPullRequestCode` body a PR panel sends.
fn body(environment: &str) -> Value {
    json!({
        "action": "openPullRequestCode",
        "environmentId": environment,
        "projectId": "proj-conn-server",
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

/// Shows Mission Control's page, as the user who opens code from it does.
fn show_mission_control(cx: &mut TestAppContext, f: &Fixture) {
    cx.update(|cx| {
        f.app.update(cx, |app, cx| {
            app.select_right_panel_tab(mission_control(), cx)
        });
    });
    render_twice(cx, f.window);
}

fn mission_control_page(
    cx: &mut TestAppContext,
    f: &Fixture,
) -> Option<Entity<crate::panels::web_panel::WebPanelHost>> {
    cx.read(|cx| {
        let panel = f.panel.read(cx);
        panel.addon_host_for_test(conn_state::MISSION_CONTROL_ADDON_ID)
    })
}

/// The calls that reached Mission Control's mounted page, as they arrived there.
fn asked(cx: &mut TestAppContext, f: &Fixture) -> Vec<(String, Value)> {
    // The page answers on another thread.
    for _ in 0..20 {
        render_twice(cx, f.window);
        cx.run_until_parked();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let document = document("thread-selected");
    let calls = locked(&document).calls.clone();
    // The mounted page itself counted as many, so the recorder is this page's.
    let invoked = mission_control_page(cx, f).map_or(0, |page| {
        cx.read(|cx| page.read(cx).invoked_tools_for_test().len())
    });
    assert_eq!(calls.len(), invoked, "every call is seen");
    calls
}

/// How often Mission Control's page was loaded again.
fn reloads(cx: &mut TestAppContext, f: &Fixture) -> usize {
    let page = mission_control_page(cx, f).expect("mounted");
    cx.read(|cx| page.read(cx).reloads_for_test())
}

/// The call for the pull request of [`body`].
fn exact_call() -> (String, Value) {
    let args = json!({"kind": "pull-request", "host": "github.com", "repository": "nckrtl/conn",
                      "number": 715});
    ("orbit_inspect".to_owned(), args)
}

fn shows(what: &str) {
    locked(&document("thread-selected")).shows = Some(what.to_owned());
}

fn shown() -> Option<String> {
    locked(&document("thread-selected")).shows.clone()
}

/// The open tabs, the shown one, and where Back goes: what a refused request leaves alone.
fn state(cx: &mut TestAppContext, f: &Fixture) -> impl PartialEq + std::fmt::Debug + use<> {
    cx.read(|cx| {
        let panel = f.panel.read(cx);
        (
            f.app.read(cx).right_panel_tabs().clone(),
            panel.tab(),
            panel.pull_request_code_return_for_test().cloned(),
        )
    })
}

/// Back returns to the pull request the code came from. Mission Control's page that still shows it
/// is only shown again. One that went elsewhere, or was closed, is asked for exactly it, never for
/// the overview.
#[gpui_kit::test]
fn open_pull_request_code_back_returns_to_the_same_pull_request(cx: &mut TestAppContext) {
    const PR: &str = "\"nckrtl/conn\"#715";
    let f = fixture(cx);
    show_mission_control(cx, &f);
    let page = mission_control_page(cx, &f).expect("mounted");
    let failure =
        |cx: &mut TestAppContext| cx.read(|cx| f.panel.read(cx).pull_request_failure_for_test());
    let goes = |cx: &mut TestAppContext, route: &str| {
        let address = cx.read(|cx| page.read(cx).resting_url());
        let address = format!("{address}#/pull-requests/conn/{route}");
        cx.update(|cx| page.update(cx, |page, cx| page.address_changed_for_test(&address, cx)));
    };
    goes(cx, "715");
    shows(PR);
    dispatch(cx, &f, &decode(body(&f.environment)));
    back(cx, &f);
    assert_eq!(tab(cx, &f), mission_control());
    assert_eq!(asked(cx, &f), [], "it is there still");
    assert_eq!(cx.read(|cx| page.read(cx).reloads_for_test()), 0);

    // An agent took the page to another pull request meanwhile.
    dispatch(cx, &f, &decode(body(&f.environment)));
    goes(cx, "9");
    shows("\"nckrtl/conn\"#9");
    back(cx, &f);
    assert_eq!(tab(cx, &f), mission_control());
    assert_eq!(asked(cx, &f), [exact_call()]);
    assert_eq!(shown().as_deref(), Some(PR), "and it is there again");
    assert_eq!(failure(cx), None);
    assert_eq!(cx.read(|cx| page.read(cx).reloads_for_test()), 0);
    goes(cx, "715");

    // Its tab was closed meanwhile.
    dispatch(cx, &f, &decode(body(&f.environment)));
    let surface = conn_state::PanelSurface::Kind(mission_control());
    cx.update(|cx| {
        f.app
            .update(cx, |app, cx| app.close_right_panel_tab(&surface, cx));
    });
    assert_eq!(tab(cx, &f), RightPanelTab::Diff);
    {
        // The page that closed took its document with it.
        let document = document("thread-selected");
        let mut document = locked(&document);
        document.shows = None;
        document.calls.clear();
    }
    back(cx, &f);
    assert_eq!(tab(cx, &f), mission_control());
    assert_eq!(asked(cx, &f), [exact_call()], "a new page, asked once");
    assert_eq!(shown().as_deref(), Some(PR));
    assert_eq!(failure(cx), None);
    let new = mission_control_page(cx, &f).expect("mounted");
    assert_ne!(new.entity_id(), page.entity_id());

    // With another thread on screen, Back changes nothing there.
    dispatch(cx, &f, &decode(body(&f.environment)));
    cx.update(|cx| {
        f.app
            .update(cx, |app, cx| app.select_thread("thread-failed", cx));
    });
    render_twice(cx, f.window);
    let before = state(cx, &f);
    back(cx, &f);
    assert_eq!(state(cx, &f), before);
}

#[gpui_kit::test]
fn open_pull_request_code_opens_native_diff_without_workspace_and_restores_back(
    cx: &mut TestAppContext,
) {
    let f = fixture(cx);
    // The caller is Mission Control's page.
    show_mission_control(cx, &f);
    assert!(cx.read(|cx| !f.panel.read(cx).diff_mounted_for_test()));

    dispatch(cx, &f, &decode(body(&f.environment)));

    // Diff opens on the pull request file, read with the request's own identity.
    assert_eq!(tab(cx, &f), RightPanelTab::Diff);
    cx.read(|cx| {
        assert_eq!(f.app.read(cx).layout().right_panel_tab, RightPanelTab::Diff);
    });
    assert_eq!(f.conn_server.count(), 1);
    let request = f.conn_server.request(0);
    assert_eq!(request.project_id, "proj-conn-server");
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

    f.conn_server
        .answer(0, contents("a\nb\nold\n", "a\nb\nnew\n"));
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
    assert_eq!(tab(cx, &f), mission_control());
    assert_eq!(asked(cx, &f), [], "the page was not asked for anything");
    assert_eq!(reloads(cx, &f), 0);
    // Back with nothing open does nothing.
    back(cx, &f);
    assert_eq!(tab(cx, &f), mission_control());
    assert_eq!((asked(cx, &f), reloads(cx, &f)), (Vec::new(), 0));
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
    let conn_server = Rc::new(FakeConnServer::default());
    cx.update(|cx| {
        panel.update(cx, |panel, cx| {
            // No project, workspace or thread for the panel, as on a fresh window.
            panel.set_context(None, None, None, None, cx);
            panel.set_environment("nick".to_owned(), cx);
            panel.set_pull_request_loader_for_test(Some(conn_server.loader()));
            panel.set_tab(mission_control(), cx);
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
    assert_eq!(conn_server.count(), 1);
    conn_server.answer(0, contents("x\n", "y\n"));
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

/// Mission Control's page reads `environmentId` from its context to build `openPullRequestCode`,
/// so the context names exactly the environment the host accepts, and a request built from it
/// opens while another environment is still refused.
#[gpui_kit::test]
fn open_pull_request_code_accepts_the_environment_the_page_context_names(cx: &mut TestAppContext) {
    let f = fixture(cx);
    // The app shows the tab, which mounts Mission Control's page.
    cx.update(|cx| {
        f.app.update(cx, |app, cx| {
            app.select_right_panel_tab(mission_control(), cx)
        });
    });
    render_twice(cx, f.window);
    let host = cx
        .read(|cx| {
            f.panel
                .read(cx)
                .addon_host_for_test(conn_state::MISSION_CONTROL_ADDON_ID)
        })
        .expect("the page is mounted");
    let context = cx.read(|cx| host.read(cx).context_for_test().clone());
    let environment = context
        .environment_id
        .clone()
        .expect("the page knows its environment");
    assert_eq!(environment, f.environment);
    let page_context = serde_json::to_value(&context).expect("context serializes");
    assert_eq!(page_context["environmentId"], json!(f.environment));

    assert_eq!(
        open(cx, &f, None, &decode(body("some-other-conn-server"))),
        Err(PullRequestCodeRefusal::EnvironmentMismatch)
    );
    assert_eq!(f.conn_server.count(), 0);
    open(cx, &f, None, &decode(body(&environment))).expect("its own environment opens");
    assert_eq!(f.conn_server.count(), 1);
    assert_eq!(tab(cx, &f), RightPanelTab::Diff);
}

#[gpui_kit::test]
fn open_pull_request_code_rejects_stale_and_unauthorized_requests(cx: &mut TestAppContext) {
    let f = fixture(cx);
    cx.update(|cx| {
        f.panel
            .update(cx, |panel, cx| panel.set_tab(mission_control(), cx));
    });
    let action = decode(body(&f.environment));
    let before = state(cx, &f);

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
        open(cx, &f, None, &decode(body("some-other-conn-server"))),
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
    assert_eq!(f.conn_server.count(), 0, "nothing refused was read");
    assert_eq!(tab(cx, &f), mission_control(), "the caller stays on screen");
    assert_eq!(shown_pull_request(cx, &f), None);
    assert_eq!(state(cx, &f), before, "nothing refused changed anything");
    cx.update(|cx| {
        f.panel.update(cx, |panel, _| {
            panel.set_pull_request_loader_for_test(Some(f.conn_server.loader()))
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
    assert_eq!(f.conn_server.count(), 2);
    f.conn_server.answer(1, contents("a\n", "newest\nline\n"));
    cx.run_until_parked();
    f.conn_server.answer(0, contents("a\n", "stale\n"));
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
    assert_eq!(saved.map(|s| s.tab), Some(mission_control()));

    // Conn Server says the pull request moved past the bound pair: an error, never another revision.
    cx.update(|cx| {
        f.panel.update(cx, |panel, cx| {
            if let Some(diff) = panel.diff_for_test() {
                diff.update(cx, |diff, cx| diff.reload(cx));
            }
        });
    });
    f.conn_server.answer(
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
        f.conn_server.request(2).head_sha.as_deref(),
        Some("3".repeat(40).as_str())
    );

    // Conn Server refuses the environment or account.
    dispatch(cx, &f, &first);
    let denied = PullRequestDiffError::from_client(&conn_client::ClientError::Rpc(json!([{
        "_tag": "Fail",
        "error": {
            "_tag": "EnvironmentAuthorizationError",
            "message": "This environment may not read pull requests.",
            "requiredScope": "read",
        },
    }])));
    f.conn_server.answer(3, Err(denied));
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
    let request = f.conn_server.request(0);
    assert_eq!(
        (request.old_path.as_str(), request.new_path.as_str()),
        ("src/old.rs", "src/new.rs")
    );
    f.conn_server
        .answer(0, contents("keep\nold\n", "keep\nnew\n"));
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
    f.conn_server.answer(1, contents("same\n", "same\n"));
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
    assert_eq!(f.conn_server.request(2).new_path, "");
    f.conn_server.answer(2, contents("one\ntwo\n", ""));
    cx.run_until_parked();
    assert_eq!(
        diff_summary(cx, &f),
        Some(Ok(vec![("gone.rs".to_owned(), 0, 2)]))
    );

    // A file Conn Server says is no longer part of the pull request.
    dispatch(
        cx,
        &f,
        &with_file(json!({ "changeType": "new", "newPath": "added.rs" })),
    );
    f.conn_server.answer(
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
    assert_eq!(f.conn_server.count(), 4);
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
    assert_eq!(f.conn_server.count(), 4);
}

/// Review threads the test serves from the same environment, recording every write.
#[derive(Default)]
struct FakeThreads {
    calls: RefCell<Vec<&'static str>>,
    replies: RefCell<Vec<conn_contract::PullRequestThreadReplyInput>>,
    resolutions: RefCell<Vec<conn_contract::PullRequestThreadResolutionInput>>,
    replied: std::cell::Cell<bool>,
    /// The head `pullRequests.detail` reports, when it moved past the pinned one.
    head: RefCell<Option<String>>,
}

struct ThreadsConnServer(Rc<FakeThreads>);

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

impl conn_panel_diff::PullRequestThreadsConnServer for ThreadsConnServer {
    fn revision(
        &self,
        _input: conn_contract::PullRequestRef,
    ) -> conn_panel_diff::review_threads::ReviewThreadFuture<
        conn_panel_diff::review_threads::CurrentRevision,
    > {
        self.0.calls.borrow_mut().push("detail");
        let head = self
            .0
            .head
            .borrow()
            .clone()
            .unwrap_or_else(|| "2".repeat(40));
        Box::pin(async move {
            Ok(conn_panel_diff::review_threads::CurrentRevision {
                base_sha: Some("1".repeat(40)),
                head_sha: Some(head),
            })
        })
    }

    fn activity(
        &self,
        input: conn_contract::PullRequestRef,
    ) -> conn_panel_diff::review_threads::ReviewThreadFuture<conn_contract::PullRequestActivity>
    {
        assert_eq!(input.project_id, "proj-conn-server");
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
        input: conn_contract::PullRequestThreadResolutionInput,
    ) -> conn_panel_diff::review_threads::ReviewThreadFuture<()> {
        self.0.calls.borrow_mut().push("setThreadResolution");
        self.0.resolutions.borrow_mut().push(input);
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
                conn_panel_diff::PullRequestThreadsLoader::new(ThreadsConnServer(Rc::clone(
                    &threads,
                ))),
            );
            panel.set_tab(mission_control(), cx);
        });
    });
    dispatch(cx, &f, &decode(body(&f.environment)));
    assert_eq!(tab(cx, &f), RightPanelTab::Diff);
    assert!(
        threads.calls.borrow().is_empty(),
        "threads load only after the pinned diff"
    );
    f.conn_server
        .answer(0, contents("a\nb\nold\n", "a\nb\nnew\n"));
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
    assert_eq!(sent.project_id, "proj-conn-server");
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
    assert_eq!(tab(cx, &f), mission_control());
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

/// A Conn Server definition lookup that records each request and answers with one target, as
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
        f.panel
            .update(cx, |panel, cx| panel.set_tab(mission_control(), cx));
    });
    let mut raw = body(&f.environment);
    raw["file"] = json!({
        "changeType": "change",
        "oldPath": "app/Http/Controller.php",
        "newPath": "app/Http/Controller.php",
    });
    dispatch(cx, f, &decode(raw));
    let index = f.conn_server.count() - 1;
    f.conn_server.answer(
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

    // The pull request file and its Back stay: Diff shows it again, and Back returns to
    // Mission Control.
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
    assert_eq!(tab(cx, &f), mission_control());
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

/// One request Orbit Hub saw: method, root path, query, body, and whether the Hub
/// allowlist accepts it.
#[derive(Clone, Debug)]
struct HubSeen {
    method: conn_desktop::orbit::hub::HubMethod,
    path: String,
    query: std::collections::BTreeMap<String, String>,
    body: Option<Value>,
    allowed: bool,
}

type HubAnswer = Result<conn_desktop::orbit::HubResponse, conn_desktop::orbit::HubError>;

/// Orbit Hub behind the app's real review adapter and `conn-orbit` client: it answers the
/// pull request lookup with the Hub project `conn-hub`, and each review with `review_status`,
/// or, while `gated`, when the test releases it.
#[derive(Default)]
struct HubServer {
    seen: std::sync::Mutex<Vec<HubSeen>>,
    review_status: std::sync::Mutex<Option<u16>>,
    gated: std::sync::atomic::AtomicBool,
    gates: std::sync::Mutex<Vec<Option<futures::channel::oneshot::Sender<()>>>>,
}

impl HubServer {
    fn seen(&self) -> Vec<HubSeen> {
        self.seen.lock().expect("seen").clone()
    }

    fn reviews(&self) -> Vec<HubSeen> {
        self.seen()
            .into_iter()
            .filter(|seen| seen.path.ends_with("/review"))
            .collect()
    }

    fn release(&self, index: usize) {
        let gate = self.gates.lock().expect("gates")[index]
            .take()
            .expect("each review is released once");
        let _ = gate.send(());
    }
}

fn hub_entry(number: i64) -> Value {
    json!({
        "projectId": "78",
        "projectSlug": "conn-hub",
        "projectTitle": "Conn",
        "projectCode": "CO",
        "repositoryId": 999,
        "host": "github.com",
        "repository": "nckrtl/conn",
        "number": number,
        "title": "Native review",
        "url": format!("https://github.com/nckrtl/conn/pull/{number}"),
        "state": "open",
        "isDraft": false,
        "headBranch": "feat/review",
        "headSha": "2".repeat(40),
        "baseBranch": "main",
        "author": { "login": "nckrtl" },
        "labels": [],
        "requestedReviewers": [],
        "requestedTeams": [],
        "reviewDecision": "review_required",
        "checksState": "passing",
        "mergeability": "mergeable",
        "additions": 1,
        "deletions": 1,
        "changedFiles": 1,
        "commentCount": 0,
        "viewerReviewRequested": true,
        "createdAt": "2026-12-17T10:00:00Z",
        "updatedAt": "2026-12-17T12:00:00Z",
        "syncedAt": "2026-12-17T12:01:00Z"
    })
}

impl conn_desktop::orbit::HubTransport for HubServer {
    fn send(
        &self,
        request: conn_desktop::orbit::HubRequest,
    ) -> conn_desktop::orbit::hub::BoxFuture<'_, HubAnswer> {
        let base = url::Url::parse("https://hub.invalid").expect("a base URL");
        let allowed = conn_desktop::orbit::hub::checked_url_with_base(&base, &request).is_ok();
        self.seen.lock().expect("seen").push(HubSeen {
            method: request.method,
            path: request.path.clone(),
            query: request.query.clone(),
            body: request
                .body
                .as_deref()
                .map(|body| serde_json::from_str(body).expect("a JSON body")),
            allowed,
        });
        let ok = |data: Value| conn_desktop::orbit::HubResponse {
            status: 200,
            body: json!({ "data": data }).to_string(),
        };
        if request.path == "/pull-requests/lookup" {
            let number = request
                .query
                .get("number")
                .and_then(|n| n.parse().ok())
                .unwrap_or_default();
            let response = ok(json!({ "entry": hub_entry(number) }));
            return Box::pin(async move { Ok(response) });
        }
        let status = self.review_status.lock().expect("status").unwrap_or(200);
        let response = if status == 200 {
            ok(json!({ "id": 1, "state": "COMMENTED" }))
        } else {
            conn_desktop::orbit::HubResponse {
                status,
                body: json!({ "error": { "code": "github.write_failed", "message": "GitHub refused the review." } })
                    .to_string(),
            }
        };
        let gate = self
            .gated
            .load(std::sync::atomic::Ordering::SeqCst)
            .then(|| {
                let (tx, rx) = futures::channel::oneshot::channel();
                self.gates.lock().expect("gates").push(Some(tx));
                rx
            });
        Box::pin(async move {
            if let Some(gate) = gate {
                let _ = gate.await;
            }
            Ok(response)
        })
    }
}

struct ReviewFixture {
    f: Fixture,
    threads: Rc<FakeThreads>,
    hub: std::sync::Arc<HubServer>,
    diff: Entity<conn_panel_diff::DiffPanel>,
}

/// The canonical pull request file open in Diff with its threads, submitting reviews through
/// the app's Hub adapter on a [`HubServer`]. Contents: `a`, `b`, then old line 3 `old`
/// replaced by new line 3 `new` (rows 2 and 3 of the only hunk).
fn review_fixture(cx: &mut TestAppContext) -> ReviewFixture {
    let f = fixture(cx);
    let threads = Rc::new(FakeThreads::default());
    let hub = std::sync::Arc::new(HubServer::default());
    let transport: std::sync::Arc<dyn conn_desktop::orbit::HubTransport> = hub.clone();
    cx.update(|cx| {
        f.panel.update(cx, |panel, cx| {
            panel.set_pull_request_threads_for_test(
                conn_panel_diff::PullRequestThreadsLoader::new(ThreadsConnServer(Rc::clone(
                    &threads,
                ))),
            );
            panel
                .set_pull_request_review_for_test(RightPanel::hub_reviews_over_for_test(transport));
            panel.set_tab(mission_control(), cx);
        });
    });
    dispatch(cx, &f, &decode(body(&f.environment)));
    let index = f.conn_server.count() - 1;
    f.conn_server
        .answer(index, contents("a\nb\nold\n", "a\nb\nnew\n"));
    cx.run_until_parked();
    let diff = cx
        .read(|cx| f.panel.read(cx).diff_for_test())
        .expect("diff mounted");
    render_twice(cx, f.window);
    ReviewFixture {
        f,
        threads,
        hub,
        diff,
    }
}

impl ReviewFixture {
    /// Drafts `text` on the added new line 3.
    fn draft(&self, cx: &mut TestAppContext, text: &str) -> u64 {
        let text = text.to_owned();
        cx.update(|cx| {
            self.diff.update(cx, |diff, cx| {
                let id = diff
                    .add_review_draft(0, 3, conn_state::review_coordinates::ReviewSide::Right, cx)
                    .expect("the added line takes a comment");
                diff.set_review_draft_body(id, text, cx);
                id
            })
        })
    }

    fn submit(
        &self,
        cx: &mut TestAppContext,
        verdict: conn_panel_diff::ReviewVerdict,
    ) -> Result<(), conn_panel_diff::ReviewSubmitError> {
        let result = cx.update(|cx| {
            self.diff
                .update(cx, |diff, cx| diff.submit_pull_request_review(verdict, cx))
        });
        cx.run_until_parked();
        result
    }

    fn drafts(&self, cx: &mut TestAppContext) -> Vec<(u64, String)> {
        cx.read(|cx| {
            self.diff
                .read(cx)
                .pull_request_review()
                .map(|review| {
                    review
                        .drafts()
                        .iter()
                        .map(|draft| (draft.id, draft.body.clone()))
                        .collect()
                })
                .unwrap_or_default()
        })
    }

    fn review_error(&self, cx: &mut TestAppContext) -> Option<conn_panel_diff::ReviewSubmitError> {
        cx.read(|cx| {
            self.diff
                .read(cx)
                .pull_request_review()
                .and_then(|review| review.error().cloned())
        })
    }

    fn activities(&self) -> usize {
        self.threads
            .calls
            .borrow()
            .iter()
            .filter(|call| **call == "activity")
            .count()
    }
}

#[gpui_kit::test]
fn pull_request_code_review_sends_the_pinned_commit_to_the_resolved_hub_project(
    cx: &mut TestAppContext,
) {
    let r = review_fixture(cx);
    let id = r.draft(cx, "Rename this");
    cx.update(|cx| {
        r.diff
            .update(cx, |diff, cx| diff.set_review_summary("One nit", cx))
    });
    render_twice(cx, r.f.window);
    let reads = r.activities();
    r.submit(cx, conn_panel_diff::ReviewVerdict::Comment)
        .expect("the review starts");

    let seen = r.hub.seen();
    assert_eq!(seen.len(), 2, "one lookup, one review: {seen:?}");
    // The Hub project is looked up from the pull request itself.
    let lookup = &seen[0];
    assert_eq!(lookup.path, "/pull-requests/lookup");
    assert_eq!(
        lookup.query.get("repository").map(String::as_str),
        Some("nckrtl/conn")
    );
    assert_eq!(lookup.query.get("number").map(String::as_str), Some("715"));
    assert_eq!(
        lookup.query.get("host").map(String::as_str),
        Some("github.com")
    );
    assert!(lookup.allowed);
    // The review goes to that slug, never the Conn Server project ID, through the allowlisted
    // shared write path, with the pinned head as `commitId`.
    let review = &seen[1];
    assert_eq!(review.method, conn_desktop::orbit::hub::HubMethod::Post);
    assert_eq!(review.path, "/pull-requests/conn-hub/715/review");
    assert!(!review.path.contains("proj-conn-server"));
    assert!(review.allowed, "the Hub allowlist accepts the review");
    assert_eq!(
        review.body,
        Some(json!({
            "verdict": "comment",
            "body": "One nit",
            "commitId": "2".repeat(40),
            "comments": [{ "path": "src/lib.rs", "body": "Rename this", "line": 3, "side": "RIGHT" }],
        }))
    );
    // The revision was checked before Hub heard of it, and the threads refreshed after.
    let calls = r.threads.calls.borrow().clone();
    assert!(calls.iter().filter(|c| **c == "detail").count() >= 2);
    assert!(r.activities() > reads, "review state refreshed: {calls:?}");
    assert!(r.drafts(cx).is_empty(), "the sent draft {id} is gone");
    cx.read(|cx| {
        let review = r.diff.read(cx).pull_request_review().expect("review");
        assert_eq!(
            review.submitted(),
            Some(conn_panel_diff::ReviewVerdict::Comment)
        );
        assert_eq!(review.summary(), "");
    });
    render_twice(cx, r.f.window);
}

#[gpui_kit::test]
fn pull_request_code_review_is_blocked_when_the_pinned_revision_changed(cx: &mut TestAppContext) {
    let r = review_fixture(cx);
    let id = r.draft(cx, "Rename this");
    // Base and head moved on the provider since the diff was pinned.
    *r.threads.head.borrow_mut() = Some("4".repeat(40));
    r.submit(cx, conn_panel_diff::ReviewVerdict::Approve)
        .expect("starts, then the revision check refuses it");
    assert!(r.hub.seen().is_empty(), "Hub never hears of it");
    assert!(matches!(
        r.review_error(cx),
        Some(conn_panel_diff::ReviewSubmitError::RevisionChanged(_))
    ));
    assert_eq!(r.drafts(cx), [(id, "Rename this".to_owned())]);
    render_twice(cx, r.f.window);
}

#[gpui_kit::test]
fn pull_request_code_review_failure_keeps_every_draft(cx: &mut TestAppContext) {
    let r = review_fixture(cx);
    let id = r.draft(cx, "Rename this");
    *r.hub.review_status.lock().expect("status") = Some(502);
    r.submit(cx, conn_panel_diff::ReviewVerdict::RequestChanges)
        .expect_err("requesting changes needs a summary");
    assert!(r.hub.seen().is_empty());
    cx.update(|cx| {
        r.diff
            .update(cx, |diff, cx| diff.set_review_summary("Please fix", cx))
    });
    r.submit(cx, conn_panel_diff::ReviewVerdict::RequestChanges)
        .expect("starts");
    assert_eq!(r.hub.reviews().len(), 1);
    assert!(matches!(
        r.review_error(cx),
        Some(conn_panel_diff::ReviewSubmitError::Failed(_))
    ));
    assert_eq!(r.drafts(cx), [(id, "Rename this".to_owned())]);
    cx.read(|cx| {
        assert_eq!(
            r.diff
                .read(cx)
                .pull_request_review()
                .map(|d| d.summary().to_owned()),
            Some("Please fix".to_owned())
        );
    });
    render_twice(cx, r.f.window);

    // The retry sends the same, kept draft.
    *r.hub.review_status.lock().expect("status") = None;
    r.submit(cx, conn_panel_diff::ReviewVerdict::RequestChanges)
        .expect("retries");
    let reviews = r.hub.reviews();
    assert_eq!(reviews.len(), 2);
    assert_eq!(
        reviews[1]
            .body
            .as_ref()
            .map(|b| b["comments"][0]["body"].clone()),
        Some(json!("Rename this"))
    );
    assert!(r.drafts(cx).is_empty());
}

#[gpui_kit::test]
fn pull_request_code_review_blocks_a_duplicate_submission_in_flight(cx: &mut TestAppContext) {
    let r = review_fixture(cx);
    r.draft(cx, "Rename this");
    r.hub.gated.store(true, std::sync::atomic::Ordering::SeqCst);
    r.submit(cx, conn_panel_diff::ReviewVerdict::Comment)
        .expect("starts");
    assert_eq!(r.hub.reviews().len(), 1);
    for verdict in conn_panel_diff::ReviewVerdict::ALL {
        assert_eq!(
            r.submit(cx, verdict),
            Err(conn_panel_diff::ReviewSubmitError::Busy)
        );
    }
    render_twice(cx, r.f.window);
    assert_eq!(r.hub.reviews().len(), 1, "no second review went out");
    r.hub.release(0);
    cx.run_until_parked();
    assert!(r.drafts(cx).is_empty());
    assert_eq!(r.hub.reviews().len(), 1);
}

#[gpui_kit::test]
fn pull_request_code_review_ignores_a_response_for_an_earlier_pull_request(
    cx: &mut TestAppContext,
) {
    let r = review_fixture(cx);
    r.draft(cx, "On PR 715");
    r.hub.gated.store(true, std::sync::atomic::Ordering::SeqCst);
    r.submit(cx, conn_panel_diff::ReviewVerdict::Comment)
        .expect("starts");

    // Another pull request opens in Diff while the review is out.
    let mut raw = body(&r.f.environment);
    raw["number"] = json!(716);
    dispatch(cx, &r.f, &decode(raw));
    let index = r.f.conn_server.count() - 1;
    r.f.conn_server
        .answer(index, contents("a\nb\nold\n", "a\nb\nnew\n"));
    cx.run_until_parked();
    let other = r.draft(cx, "On PR 716");
    let threads_before = cx.read(|cx| {
        r.diff
            .read(cx)
            .review_threads()
            .map(|review| review.load_state().clone())
    });

    r.hub.release(0);
    cx.run_until_parked();
    cx.read(|cx| {
        let diff = r.diff.read(cx);
        assert_eq!(diff.pull_request_source().map(|s| s.number), Some(716));
        let shown = diff.pull_request_review().expect("PR 716's review");
        assert_eq!(
            shown.drafts().iter().map(|d| d.id).collect::<Vec<_>>(),
            [other],
            "PR 716's draft is untouched"
        );
        assert_eq!(shown.submitted(), None, "no success shows on PR 716");
        assert_eq!(shown.error(), None);
        assert_eq!(
            diff.review_threads()
                .map(|review| review.load_state().clone()),
            threads_before,
            "PR 715's refresh never lands on PR 716"
        );
    });
    render_twice(cx, r.f.window);
}

#[gpui_kit::test]
fn pull_request_code_review_approves_with_no_inline_comments(cx: &mut TestAppContext) {
    let r = review_fixture(cx);
    r.submit(cx, conn_panel_diff::ReviewVerdict::Approve)
        .expect("a bare approval starts");
    let reviews = r.hub.reviews();
    assert_eq!(reviews.len(), 1);
    assert_eq!(reviews[0].path, "/pull-requests/conn-hub/715/review");
    assert_eq!(
        reviews[0].body,
        Some(json!({
            "verdict": "approve",
            "body": "",
            "commitId": "2".repeat(40),
            "comments": [],
        }))
    );
    cx.read(|cx| {
        assert_eq!(
            r.diff
                .read(cx)
                .pull_request_review()
                .and_then(|d| d.submitted()),
            Some(conn_panel_diff::ReviewVerdict::Approve)
        );
    });
    render_twice(cx, r.f.window);
}

#[gpui_kit::test]
fn pull_request_code_review_keeps_replies_resolution_and_back_working(cx: &mut TestAppContext) {
    let r = review_fixture(cx);
    let id = r.draft(cx, "New comment");
    // The new draft sits on the same line as the existing thread, after it.
    let rows = cx.read(|cx| r.diff.read(cx).review_rows_for_test());
    let thread_at = rows
        .iter()
        .position(|row| row == "T thread-1")
        .expect("thread");
    assert_eq!(rows[thread_at - 1], "L 0:3");
    assert_eq!(rows[thread_at + 1], format!("D {id}"));
    r.submit(cx, conn_panel_diff::ReviewVerdict::Comment)
        .expect("starts");
    assert!(r.drafts(cx).is_empty());

    // Replies and resolution still go through Conn Server, not Hub.
    let hub_requests = r.hub.seen().len();
    cx.update(|cx| {
        r.diff.update(cx, |diff, cx| {
            diff.set_review_reply_draft("thread-1", "Thanks", cx);
            diff.submit_review_reply("thread-1", cx)
                .expect("the reply starts");
        });
    });
    cx.run_until_parked();
    cx.update(|cx| {
        r.diff.update(cx, |diff, cx| {
            diff.set_review_thread_resolved("thread-1", true, cx)
                .expect("resolving starts");
        });
    });
    cx.run_until_parked();
    assert_eq!(r.hub.seen().len(), hub_requests, "Hub saw neither");
    let reply = r.threads.replies.borrow()[0].clone();
    assert_eq!(reply.body, "Thanks");
    assert_eq!(reply.project_id, "proj-conn-server");
    let resolution = r.threads.resolutions.borrow()[0].clone();
    assert!(resolution.resolved);
    assert_eq!(resolution.thread_id, "thread-1");
    cx.read(|cx| {
        let review = r.diff.read(cx).review_threads().expect("threads");
        assert_eq!(review.draft("thread-1"), "");
    });
    render_twice(cx, r.f.window);

    // A pending draft survives Back and shows again when the pull request reopens.
    let kept = r.draft(cx, "Survives Back");
    back(cx, &r.f);
    assert_eq!(tab(cx, &r.f), mission_control());
    cx.read(|cx| assert!(r.diff.read(cx).pull_request_source().is_none()));
    dispatch(cx, &r.f, &decode(body(&r.f.environment)));
    let index = r.f.conn_server.count() - 1;
    r.f.conn_server
        .answer(index, contents("a\nb\nold\n", "a\nb\nnew\n"));
    cx.run_until_parked();
    assert_eq!(r.drafts(cx), [(kept, "Survives Back".to_owned())]);
    let rows = cx.read(|cx| r.diff.read(cx).review_rows_for_test());
    assert!(rows.contains(&format!("D {kept}")), "{rows:?}");
}
