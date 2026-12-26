//! Cmd-hover and Cmd-click on pull request code, through real pointer events in a window.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use conn_contract::source::{DefinitionRequest, DefinitionTarget, SourceLines, SourceLocation};
use conn_contract::{ReviewDiffChangeType, ReviewDiffFileContentsResult};
use conn_theme::Tokens;
use gpui_kit::test::{ClickOptions, TestEventExt as _, TestWindowExt as _};
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, Modifiers, TestAppContext, point, px};

use crate::definitions::tests::identity;
use crate::{
    DefinitionCandidate, DiffPanel, DiffPanelEvent, PullRequestContentsLoader,
    PullRequestDefinitionLookup, PullRequestDefinitions, PullRequestDiffSource,
};

const BASE: &str = "1111111111111111111111111111111111111111";
const HEAD: &str = "2222222222222222222222222222222222222222";
const OLD: &str = "Base::keep();\nUser::old();\n";
const NEW: &str = "Base::keep();\nUser::find();\n";
/// Unified rows of the one hunk: context, removed, added.
const CONTEXT: &str = "diff-code.0.0.0.right";
const REMOVED: &str = "diff-code.0.0.1.right";
const ADDED: &str = "diff-code.0.0.2.right";
const CONTEXT_LEFT: &str = "diff-code.0.0.0.left";

fn source() -> PullRequestDiffSource {
    PullRequestDiffSource {
        environment_id: "env-conn-server".to_owned(),
        project_id: "project-conn".to_owned(),
        host: "github.com".to_owned(),
        expected_account_id: None,
        repository: "nckrtl/conn".to_owned(),
        number: 715,
        base_sha: BASE.to_owned(),
        head_sha: HEAD.to_owned(),
        change_type: ReviewDiffChangeType::Change,
        old_path: "app/Http/Controller.php".to_owned(),
        new_path: "app/Http/Controller.php".to_owned(),
        binary: false,
    }
}

fn candidate(thread: &str) -> DefinitionCandidate {
    DefinitionCandidate {
        environment_id: "env-conn-server".to_owned(),
        thread_id: thread.to_owned(),
        repository: Some(identity("github.com/nckrtl/conn", None)),
    }
}

fn loader() -> PullRequestContentsLoader {
    PullRequestContentsLoader::new(|_| {
        Box::pin(async {
            Ok(ReviewDiffFileContentsResult {
                old_contents: OLD.to_owned(),
                new_contents: NEW.to_owned(),
            })
        })
    })
}

/// A Conn Server double: records each lookup and answers with `reply`, as `conn-client` hands it
/// over (an unverified answer is already an empty list there).
#[derive(Default)]
struct ConnServer {
    requests: RefCell<Vec<(DefinitionRequest, bool)>>,
    reply: RefCell<Vec<DefinitionTarget>>,
}

impl ConnServer {
    fn verified() -> Rc<Self> {
        let conn_server = Rc::new(Self::default());
        conn_server.reply.borrow_mut().push(DefinitionTarget {
            path: "app/Models/User.php".to_owned(),
            lines: SourceLines {
                start_line: 9,
                end_line: 40,
            },
        });
        conn_server
    }

    fn lookup(self: &Rc<Self>) -> PullRequestDefinitionLookup {
        let conn_server = Rc::clone(self);
        PullRequestDefinitionLookup::new(move |request, hover| {
            conn_server.requests.borrow_mut().push((request, hover));
            let reply = conn_server.reply.borrow().clone();
            Box::pin(async move { Ok(reply) })
        })
    }

    fn requests(&self) -> Vec<(DefinitionRequest, bool)> {
        self.requests.borrow().clone()
    }
}

struct Fixture {
    window: AnyWindowHandle,
    panel: Entity<DiffPanel>,
    events: Rc<RefCell<Vec<DiffPanelEvent>>>,
}

fn open(
    cx: &mut TestAppContext,
    source: PullRequestDiffSource,
    definitions: Option<PullRequestDefinitions>,
) -> Fixture {
    let (window, panel) = cx.update(|cx| {
        gpui_kit::init(cx);
        let theme = conn_theme::theme_by_id("dark-ocean").expect("dark-ocean is built in");
        let tokens = Tokens::derive(&theme);
        gpui_kit::open_window(Default::default(), cx, |_, cx| {
            cx.new(|_| DiffPanel::new(tokens, None))
        })
        .expect("test window opens")
    });
    let events = Rc::new(RefCell::new(Vec::new()));
    let log = Rc::clone(&events);
    cx.update(|cx| {
        cx.subscribe(&panel, move |_, event: &DiffPanelEvent, _| {
            log.borrow_mut().push(event.clone());
        })
        .detach();
    });
    panel.update(cx, |panel, cx| {
        panel.set_active(true, cx);
        panel
            .open_pull_request_diff(source, loader(), cx)
            .expect("opens");
        panel.set_pull_request_definitions(definitions, cx);
    });
    cx.run_until_parked();
    let fixture = Fixture {
        window,
        panel,
        events,
    };
    fixture.render(cx);
    fixture
}

impl Fixture {
    fn render(&self, cx: &mut TestAppContext) {
        cx.update_window(self.window, |_, window, cx| window.render_frame(cx))
            .expect("renders");
    }

    fn has_cell(&self, cx: &mut TestAppContext, id: &'static str) -> bool {
        cx.update_window(self.window, |_, window, _| window.try_find(id).is_some())
            .expect("window")
    }

    /// Holds Cmd and moves the pointer onto the first character of `id`'s code.
    fn cmd_hover(&self, cx: &mut TestAppContext, id: &'static str) {
        cx.update_window(self.window, |_, window, cx| {
            let origin = window.find(id).bounds().origin;
            window.change_modifiers(Modifiers::secondary_key(cx), cx);
            window.pointer_move(origin + point(px(1.0), px(5.0)), None, cx);
        })
        .expect("hover");
        // Past the hover debounce.
        cx.executor().advance_clock(Duration::from_millis(120));
        cx.run_until_parked();
        self.render(cx);
    }

    fn cmd_click(&self, cx: &mut TestAppContext, id: &'static str) {
        cx.update_window(self.window, |_, window, cx| {
            let options = ClickOptions::new()
                .with_offset(point(px(1.0), px(5.0)))
                .with_modifiers(Modifiers::secondary_key(cx));
            window.click_with_options(id, options, cx);
        })
        .expect("click");
        cx.run_until_parked();
    }

    fn hover_state(
        &self,
        cx: &mut TestAppContext,
    ) -> Option<(
        String,
        Option<Result<SourceLocation, crate::DefinitionRefusal>>,
    )> {
        self.panel
            .read_with(cx, |panel, _| panel.definition_hover_state())
    }

    fn events(&self) -> Vec<DiffPanelEvent> {
        self.events.borrow().clone()
    }
}

fn definitions(
    conn_server: &Rc<ConnServer>,
    candidates: Vec<DefinitionCandidate>,
) -> PullRequestDefinitions {
    PullRequestDefinitions {
        lookup: conn_server.lookup(),
        candidates,
    }
}

fn user_location() -> SourceLocation {
    SourceLocation {
        path: "app/Models/User.php".to_owned(),
        lines: Some(SourceLines {
            start_line: 9,
            end_line: 9,
        }),
    }
}

#[gpui_kit::test]
fn cmd_hover_then_click_navigates_at_the_head_revision(cx: &mut TestAppContext) {
    let conn_server = ConnServer::verified();
    let f = open(
        cx,
        source(),
        Some(definitions(&conn_server, vec![candidate("thread-1")])),
    );

    f.cmd_hover(cx, ADDED);
    let requests = conn_server.requests();
    assert_eq!(requests.len(), 1, "one hover lookup");
    let (request, hover) = &requests[0];
    assert!(*hover, "Cmd-hover asks with mode=hover");
    assert_eq!(request.thread_id, "thread-1");
    assert_eq!(request.query.path, "app/Http/Controller.php");
    assert_eq!(request.query.line, 2);
    assert_eq!(request.query.column, 1);
    assert_eq!(
        request.query.expected_line.as_deref(),
        Some("User::find();")
    );
    assert_eq!(request.expected_head_sha.as_deref(), Some(HEAD));
    assert_eq!(
        f.hover_state(cx),
        Some(("thread-1".to_owned(), Some(Ok(user_location()))))
    );

    // The resolved hover answers the click without asking again.
    f.cmd_click(cx, ADDED);
    assert_eq!(conn_server.requests().len(), 1);
    assert_eq!(
        f.events(),
        vec![DiffPanelEvent::Definition {
            thread_id: "thread-1".to_owned(),
            location: user_location(),
        }]
    );
}

#[gpui_kit::test]
fn a_cmd_click_without_a_hover_asks_for_the_first_definition(cx: &mut TestAppContext) {
    let conn_server = ConnServer::verified();
    let f = open(
        cx,
        source(),
        Some(definitions(&conn_server, vec![candidate("thread-1")])),
    );
    // A context row in the unified view reads the head at its new line.
    f.cmd_click(cx, CONTEXT);
    let requests = conn_server.requests();
    let (request, hover) = requests.last().expect("a lookup");
    assert!(!*hover, "Cmd-click asks with mode=first");
    assert_eq!(request.query.line, 1);
    assert_eq!(
        request.query.expected_line.as_deref(),
        Some("Base::keep();")
    );
    assert_eq!(request.expected_head_sha.as_deref(), Some(HEAD));
    assert_eq!(f.events().len(), 1);
}

#[gpui_kit::test]
fn the_split_left_side_reads_the_base_revision(cx: &mut TestAppContext) {
    let conn_server = ConnServer::verified();
    let f = open(
        cx,
        source(),
        Some(definitions(&conn_server, vec![candidate("thread-1")])),
    );
    f.panel.update(cx, |panel, cx| panel.toggle_view_mode(cx));
    f.render(cx);
    f.cmd_hover(cx, CONTEXT_LEFT);
    let requests = conn_server.requests();
    let (request, _) = requests.last().expect("a lookup");
    assert_eq!(request.query.line, 1);
    assert_eq!(request.expected_head_sha.as_deref(), Some(BASE));
    assert!(matches!(f.hover_state(cx), Some((_, Some(Ok(_))))));
}

#[gpui_kit::test]
fn an_unverified_answer_suppresses_hover_and_click(cx: &mut TestAppContext) {
    // An older Conn Server, or a checkout at another commit: conn-client hands over no target.
    let conn_server = Rc::new(ConnServer::default());
    let f = open(
        cx,
        source(),
        Some(definitions(&conn_server, vec![candidate("thread-1")])),
    );
    f.cmd_hover(cx, ADDED);
    assert_eq!(conn_server.requests().len(), 1);
    assert_eq!(
        f.hover_state(cx),
        Some((
            "thread-1".to_owned(),
            Some(Err(crate::DefinitionRefusal::NoMatch))
        ))
    );
    f.cmd_click(cx, ADDED);
    assert_eq!(conn_server.requests().len(), 2, "the click asks once more");
    assert!(f.events().is_empty(), "nothing navigates");
}

#[gpui_kit::test]
fn no_or_ambiguous_threads_never_look_up(cx: &mut TestAppContext) {
    for candidates in [
        Vec::new(),
        vec![candidate("thread-1"), candidate("thread-2")],
        vec![DefinitionCandidate {
            environment_id: "env-other".to_owned(),
            ..candidate("thread-1")
        }],
    ] {
        let conn_server = ConnServer::verified();
        let f = open(cx, source(), Some(definitions(&conn_server, candidates)));
        f.cmd_hover(cx, ADDED);
        f.cmd_click(cx, ADDED);
        assert!(conn_server.requests().is_empty(), "no thread is chosen");
        assert!(f.hover_state(cx).is_none());
        assert!(f.events().is_empty());
    }
}

#[gpui_kit::test]
fn removed_rows_plain_pointers_and_non_php_files_never_look_up(cx: &mut TestAppContext) {
    let conn_server = ConnServer::verified();
    let f = open(
        cx,
        source(),
        Some(definitions(&conn_server, vec![candidate("thread-1")])),
    );
    f.cmd_hover(cx, REMOVED);
    f.cmd_click(cx, REMOVED);
    // Without Cmd, the pointer only moves and clicks.
    cx.update_window(f.window, |_, window, cx| {
        window.change_modifiers(Modifiers::default(), cx);
        let origin = window.find(ADDED).bounds().origin;
        window.pointer_move(origin + point(px(1.0), px(5.0)), None, cx);
        window.click_at(ADDED, point(px(1.0), px(5.0)), cx);
    })
    .expect("plain pointer");
    cx.executor().advance_clock(Duration::from_millis(120));
    cx.run_until_parked();
    assert!(conn_server.requests().is_empty());
    assert!(f.events().is_empty());

    let mut rust = source();
    rust.old_path = "src/lib.rs".to_owned();
    rust.new_path = "src/lib.rs".to_owned();
    let conn_server = ConnServer::verified();
    let f = open(
        cx,
        rust,
        Some(definitions(&conn_server, vec![candidate("thread-1")])),
    );
    f.cmd_click(cx, ADDED);
    assert!(conn_server.requests().is_empty());
    assert!(f.events().is_empty());
}

#[gpui_kit::test]
fn binary_files_and_panels_without_definitions_draw_no_code_targets(cx: &mut TestAppContext) {
    let conn_server = ConnServer::verified();
    let f = open(cx, source(), None);
    assert!(!f.has_cell(cx, ADDED), "plain rows without definitions");

    let mut binary = source();
    binary.binary = true;
    let f = open(
        cx,
        binary,
        Some(definitions(&conn_server, vec![candidate("thread-1")])),
    );
    assert!(!f.has_cell(cx, ADDED));
    assert!(conn_server.requests().is_empty());
}

#[gpui_kit::test]
fn closing_or_reopening_the_file_drops_its_definitions(cx: &mut TestAppContext) {
    let conn_server = ConnServer::verified();
    let f = open(
        cx,
        source(),
        Some(definitions(&conn_server, vec![candidate("thread-1")])),
    );
    assert!(f.has_cell(cx, ADDED));
    f.panel.update(cx, |panel, cx| {
        panel
            .open_pull_request_diff(source(), loader(), cx)
            .expect("reopens");
    });
    cx.run_until_parked();
    f.render(cx);
    assert!(
        !f.has_cell(cx, ADDED),
        "the shell sets them again for a new file"
    );
    f.panel.update(cx, |panel, cx| {
        panel.set_pull_request_definitions(
            Some(definitions(&conn_server, vec![candidate("t")])),
            cx,
        );
        panel.close_pull_request_diff(cx);
        // Nothing to resolve in without a pull request file.
        panel.set_pull_request_definitions(
            Some(definitions(&conn_server, vec![candidate("t")])),
            cx,
        );
    });
    assert!(
        f.panel
            .read_with(cx, |panel, _| panel.definitions.is_none())
    );
}
