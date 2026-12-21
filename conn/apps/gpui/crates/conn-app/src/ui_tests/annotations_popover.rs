//! The Browser toolbar's single Annotations button and the queue popover it opens: historical
//! queue access, status dots on numbered circles, and no in-page browser Annotate mode or
//! browser-specific shortcut interception.

use conn_contract::AnnotationStatus;
use conn_contract::support::JsNumber;
use conn_state::{AnnotationQueueState, AnnotationRecord, AnnotationRecordSource};

use super::*;
use crate::panels::annotations::{
    NUMBER_BADGE_PX, annotation_status, is_annotation_toggle_shortcut,
};
use crate::panels::chrome::STATUS_DOT_OUTER_PX;

const BUTTON: &str = "browser-annotations-queue";

fn record(id: &str, number: i64, status: AnnotationStatus, question: bool) -> AnnotationRecord {
    AnnotationRecord {
        id: id.to_owned(),
        comment: format!("Fix #{number}"),
        source: Some(AnnotationRecordSource::Browser),
        url: Some("http://localhost:3000/settings".to_owned()),
        pathname: Some("/settings".to_owned()),
        element: Some("button".to_owned()),
        element_path: None,
        x: Some(JsNumber(50.0)),
        y: Some(JsNumber(25.0)),
        width: Some(JsNumber(1200.0)),
        height: Some(JsNumber(800.0)),
        bounding_box: None,
        is_fixed: None,
        timestamp: None,
        component: None,
        components: None,
        controller: None,
        route: None,
        react: None,
        screen_size: None,
        scroll_position: None,
        breakpoint: None,
        appearance: None,
        change: None,
        metadata: None,
        screenshot: None,
        project_id: "proj-1".to_owned(),
        number: JsNumber(number as f64),
        revision: JsNumber(1.0),
        status,
        summary: None,
        question: question.then_some(true),
        has_screenshot: false,
        created_at: "2026-11-21T18:00:00Z".to_owned(),
        claimed_at: None,
        completed_at: None,
        queued_thread_id: None,
        claimed_by_thread_id: None,
        source_thread_id: None,
        source_draft_id: None,
    }
}

fn ann_id(prefix: &str, id: &str) -> gpui_kit::SharedString {
    gpui_kit::SharedString::from(format!("{prefix}-{id}"))
}

fn queue() -> Vec<AnnotationRecord> {
    let mut work = record("work", 12, AnnotationStatus::InProgress, false);
    work.claimed_by_thread_id = Some("thread-worker".to_owned());
    vec![
        record("done", 37, AnnotationStatus::Done, false),
        record("wait", 8, AnnotationStatus::Todo, false),
        work,
        record("ask", 9, AnnotationStatus::Todo, true),
    ]
}

/// The title of the thread that claimed `work`.
fn claimers() -> conn_state::ClaimerTitles {
    conn_state::ClaimerTitles::from([("thread-worker".to_owned(), "Header fixes".to_owned())])
}

type Page = gpui_kit::WeakEntity<crate::panels::BrowserPanelHandle>;

/// A Browser tab on screen with `records` in the project's queue.
fn mount_browser(
    cx: &mut TestAppContext,
    records: Vec<AnnotationRecord>,
    project_ready: bool,
) -> (AnyWindowHandle, Entity<ConnApp>, Page) {
    let (window, app) = mount_two_thread_app(cx);
    let (_, page) = open_thread_browser(cx, window, &app, "thread-selected");
    cx.update(|cx| {
        let panel = app.read(cx).right_panel_for_test().clone();
        panel.update(cx, |p, cx| {
            p.set_annotations(records, claimers(), Default::default(), project_ready, cx);
        });
    });
    render_frames(cx, window);
    (window, app, page)
}

fn click(cx: &mut TestAppContext, window: AnyWindowHandle, id: &'static str) {
    let _ = cx.update_window(window, |_, window, cx| {
        window.click(id, cx);
        window.render_frame(cx);
    });
    cx.run_until_parked();
}

fn state<R>(
    cx: &mut TestAppContext,
    page: &Page,
    read: impl FnOnce(&crate::panels::annotations::AnnotationUiState) -> R,
) -> R {
    cx.update(|cx| {
        let page = page.upgrade().expect("the browser is alive");
        read(page.read(cx).annotations_for_test())
    })
}

fn open_popover(cx: &mut TestAppContext, window: AnyWindowHandle, page: &Page) {
    click(cx, window, BUTTON);
    assert!(
        state(cx, page, |a| a.queue_open),
        "the Annotations button opens the popover"
    );
}

/// Focuses the page, as pressing on it does.
fn focus_page(cx: &mut TestAppContext, window: AnyWindowHandle, page: &Page) {
    let page = page.upgrade().expect("the browser is alive");
    let _ = cx.update_window(window, |_, window, cx| {
        page.update(cx, |p, cx| p.focus_for_test(window, cx));
        window.render_frame(cx);
    });
}

#[gpui_kit::test]
fn one_toolbar_button_opens_the_annotations_popover(cx: &mut TestAppContext) {
    let (window, _app, page) = mount_browser(cx, queue(), true);
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        // One button, named for the queue; the old annotate and list buttons are gone.
        assert_eq!(window.find_all_by_label("Annotations (1 waiting)").len(), 1);
        assert!(window.try_find_by_label("Annotate page").is_none());
        assert!(window.try_find_by_label("Stop annotating page").is_none());
        assert!(
            window
                .try_find_by_label("Annotations queue (1 waiting)")
                .is_none()
        );
        assert!(window.try_find_by_label("Annotations queue").is_none());
    });
    assert!(!state(cx, &page, |a| a.queue_open));

    open_popover(cx, window, &page);
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find_by_label("Annotations queue").is_some());
        // Browser capture belongs to standalone macOS Annotator: no in-page Annotate button or switch.
        assert!(window.try_find_by_label("Annotate page").is_none());
        assert!(window.try_find_by_label("Annotate").is_none());
        assert!(window.try_find("annotations-annotate-row").is_none());
        assert!(window.try_find("annotations-annotate-switch").is_none());
    });

    click(cx, window, BUTTON);
    assert!(
        !state(cx, &page, |a| a.queue_open),
        "the same button closes it"
    );
}

#[gpui_kit::test]
fn the_browser_popover_exposes_historical_queue_without_an_annotate_switch(
    cx: &mut TestAppContext,
) {
    let (window, _app, page) = mount_browser(cx, queue(), true);
    open_popover(cx, window, &page);
    assert!(!state(cx, &page, |a| a.annotating));
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find(ann_id("ann-badge", "done")).is_some());
        assert!(window.try_find(ann_id("ann-badge", "wait")).is_some());
        assert!(window.try_find(ann_id("ann-badge", "work")).is_some());
        assert!(window.try_find(ann_id("ann-badge", "ask")).is_some());
        assert!(window.try_find("annotations-annotate-row").is_none());
        assert!(window.try_find("annotations-annotate-switch").is_none());
        assert!(window.try_find("annotations-watch-row").is_none());
        assert!(window.try_find("ann-queue-send-waiting").is_none());
    });
}

#[gpui_kit::test]
fn browser_focus_does_not_intercept_annotation_shortcuts(cx: &mut TestAppContext) {
    let (window, _app, page) = mount_browser(cx, queue(), true);
    open_popover(cx, window, &page);
    focus_page(cx, window, &page);

    for chord in [
        "cmd-shift-a",
        "ctrl-shift-a",
        "cmd-alt-a",
        "cmd-alt-shift-a",
    ] {
        let _ = cx.update_window(window, |_, window, cx| {
            window.key_down(chord, false, cx);
            window.render_frame(cx);
        });
        assert!(
            !state(cx, &page, |a| a.annotating),
            "{chord} must not activate an in-page browser annotation mode"
        );
    }
}

#[gpui_kit::test]
fn done_annotations_show_a_status_dot_not_text(cx: &mut TestAppContext) {
    let (window, _app, page) = mount_browser(cx, queue(), true);
    open_popover(cx, window, &page);
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        // The status is readable through the row's accessible name, and is no label of its own.
        assert!(window.try_find_by_label("Annotation #37, Done").is_some());
        assert!(
            window
                .try_find_by_label("Annotation #12, Working · Header fixes")
                .is_some()
        );
        assert!(
            window
                .try_find_by_label("Annotation #9, Question")
                .is_some()
        );
        assert!(window.try_find_by_label("Annotation #8, Waiting").is_some());
        assert!(window.find_all_by_label("Done").is_empty());

        // Done, working and question rows have a dot on the circle's top right; waiting has none.
        for id in ["done", "work", "ask"] {
            let badge = window.find(ann_id("ann-badge", id)).bounds();
            let dot = window.find(ann_id("ann-status-dot", id)).bounds();
            assert!(
                (f32::from(dot.size.width) - STATUS_DOT_OUTER_PX).abs() < 0.5,
                "the dot is the shared 10px cutout disc"
            );
            assert!(
                dot.center().x > badge.center().x && dot.center().y < badge.center().y,
                "the dot sits at the circle's top right ({id})"
            );
        }
        assert!(window.try_find(ann_id("ann-status-dot", "wait")).is_none());
    });
}

#[gpui_kit::test]
fn the_number_circle_keeps_its_size_for_one_and_two_digits(cx: &mut TestAppContext) {
    let (window, _app, page) = mount_browser(cx, queue(), true);
    open_popover(cx, window, &page);
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        for id in ["done", "wait", "work", "ask"] {
            let size = window.find(ann_id("ann-badge", id)).bounds().size;
            assert_eq!(f32::from(size.width), NUMBER_BADGE_PX, "{id} width");
            assert_eq!(f32::from(size.height), NUMBER_BADGE_PX, "{id} height");
        }
    });
}

#[gpui_kit::test]
fn the_toolbar_button_shows_the_waiting_count_and_stays_one_button(cx: &mut TestAppContext) {
    let (window, _app, page) = mount_browser(cx, Vec::new(), true);
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(window.find_all_by_label("Annotations").len(), 1);
    });
    open_popover(cx, window, &page);
    // Nothing queued: the empty state stays clean with no in-page Annotate switch.
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(
            window.find_all_by_label("Annotations").len(),
            2,
            "button and heading"
        );
        assert!(window.try_find_by_label("Annotate").is_none());
        assert!(window.try_find("annotations-annotate-row").is_none());
    });
}

#[test]
fn status_dots_follow_the_status_mapping_of_conn() {
    let theme = conn_theme::theme_by_id("dark-ocean").expect("dark-ocean is built in");
    let tokens = Tokens::derive(&theme);
    let (label, dot) = annotation_status(AnnotationQueueState::Done, &tokens);
    assert_eq!((label, dot), ("Done", Some(tokens.success)));
    let (label, dot) = annotation_status(AnnotationQueueState::Working, &tokens);
    assert_eq!((label, dot), ("Working", Some(tokens.info)));
    let (label, dot) = annotation_status(AnnotationQueueState::Question, &tokens);
    assert_eq!((label, dot), ("Question", Some(tokens.warning)));
    let (label, dot) = annotation_status(AnnotationQueueState::Waiting, &tokens);
    assert_eq!((label, dot), ("Waiting", None));
}

#[test]
fn the_shortcut_is_cmd_or_ctrl_shift_a_without_option() {
    let key = |text: &'static str| gpui_kit::Keystroke::parse(text).expect("a valid keystroke");
    assert!(is_annotation_toggle_shortcut(&key("cmd-shift-a")));
    assert!(is_annotation_toggle_shortcut(&key("ctrl-shift-a")));
    assert!(!is_annotation_toggle_shortcut(&key("cmd-alt-shift-a")));
    assert!(!is_annotation_toggle_shortcut(&key("cmd-a")));
    assert!(!is_annotation_toggle_shortcut(&key("shift-a")));
    assert!(!is_annotation_toggle_shortcut(&key("cmd-shift-b")));
}

// ---------------------------------------------------------------------------------------------
// Move to… (8D-1b Pt2): an Orbit-managed pin moves to another thread of the same Orbit Project.
// ---------------------------------------------------------------------------------------------

mod move_to {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::*;
    use crate::panels::annotations::{AnnotationAction, AnnotationMoves, MoveDestination};

    const OWNER: &str = "thread-selected";

    /// A waiting pin of `owner` with Hub id `id` at `revision`.
    fn owned(id: &str, number: i64, revision: f64) -> AnnotationRecord {
        AnnotationRecord {
            source_thread_id: Some(OWNER.to_owned()),
            revision: JsNumber(revision),
            ..record(id, number, AnnotationStatus::Todo, false)
        }
    }

    fn pins() -> Vec<AnnotationRecord> {
        let mut drafted = record("43", 4, AnnotationStatus::Todo, false);
        drafted.source_draft_id = Some("draft-1".to_owned());
        vec![
            owned("41", 1, 3.0),
            owned("42", 2, 1.5),
            owned("browser-ann-1-2", 3, 1.0),
            drafted,
        ]
    }

    fn destination() -> MoveDestination {
        MoveDestination {
            environment_id: "env-b-server".to_owned(),
            thread_id: "thread-b1".to_owned(),
            title: "B thread".to_owned(),
            environment_label: Some("task-b".to_owned()),
        }
    }

    fn managed() -> AnnotationMoves {
        AnnotationMoves {
            owner_thread: Some(OWNER.to_owned()),
            destinations: vec![destination()],
            unavailable: None,
        }
    }

    /// A Browser tab showing `records` with `moves`, its popover open, and the actions it emits.
    fn mount(
        cx: &mut TestAppContext,
        records: Vec<AnnotationRecord>,
        moves: AnnotationMoves,
    ) -> (AnyWindowHandle, Page, Rc<RefCell<Vec<AnnotationAction>>>) {
        let (window, app) = mount_two_thread_app(cx);
        let (_, page) = open_thread_browser(cx, window, &app, OWNER);
        let emitted: Rc<RefCell<Vec<AnnotationAction>>> = Rc::default();
        let sink = emitted.clone();
        cx.update(|cx| {
            let panel = app.read(cx).right_panel_for_test().clone();
            panel.update(cx, |p, cx| {
                p.set_annotations(records, claimers(), moves, true, cx);
            });
            let browser = page.upgrade().expect("the browser is alive");
            cx.subscribe(&browser, move |_, event: &AnnotationAction, _| {
                sink.borrow_mut().push(event.clone());
            })
            .detach();
        });
        render_frames(cx, window);
        open_popover(cx, window, &page);
        (window, page, emitted)
    }

    fn click_id(cx: &mut TestAppContext, window: AnyWindowHandle, id: &str) {
        let _ = cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click(gpui_kit::SharedString::from(id.to_owned()), cx);
            window.render_frame(cx);
        });
        cx.run_until_parked();
    }

    fn shown(cx: &mut TestAppContext, window: AnyWindowHandle, id: &str) -> bool {
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window
                .try_find(gpui_kit::SharedString::from(id.to_owned()))
                .is_some()
        })
        .expect("mounted window")
    }

    #[gpui_kit::test]
    fn a_managed_pin_moves_to_a_listed_thread_at_its_revision(cx: &mut TestAppContext) {
        let (window, page, emitted) = mount(cx, pins(), managed());
        assert!(shown(cx, window, "ann-move-41"));
        assert!(!shown(cx, window, "ann-move-list-41"), "closed until asked");

        click_id(cx, window, "ann-move-41");
        assert_eq!(
            state(cx, &page, |a| a.moving.clone()),
            Some("41".to_owned())
        );
        assert!(shown(cx, window, "ann-move-list-41"));
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window
                    .try_find_by_label("Move annotation #1 to B thread · task-b")
                    .is_some()
            );
        })
        .expect("mounted window");

        click_id(cx, window, "ann-move-41-to-env-b-server-thread-b1");
        let actions = emitted.borrow().clone();
        assert!(
            matches!(
                actions.as_slice(),
                [AnnotationAction::Reassign { id, expected_revision: 3, to_environment_id, to_thread_id }]
                    if id == "41" && to_environment_id == "env-b-server" && to_thread_id == "thread-b1"
            ),
            "{actions:?}"
        );
        assert_eq!(
            state(cx, &page, |a| a.moving.clone()),
            None,
            "the list closes"
        );
    }

    /// A fractional revision, a local id and a draft's pin show the control disabled: it opens
    /// no list and emits nothing.
    #[gpui_kit::test]
    fn pins_that_cannot_move_show_a_disabled_control(cx: &mut TestAppContext) {
        let (window, page, emitted) = mount(cx, pins(), managed());
        for id in ["42", "browser-ann-1-2", "43"] {
            let control = format!("ann-move-{id}");
            assert!(shown(cx, window, &control), "{control}");
            click_id(cx, window, &control);
            assert_eq!(state(cx, &page, |a| a.moving.clone()), None, "{control}");
            assert!(!shown(cx, window, &format!("ann-move-list-{id}")));
        }
        assert!(emitted.borrow().is_empty());
    }

    /// An unmanaged project's pins offer no move, even with a numeric id and a revision from 1.
    #[gpui_kit::test]
    fn an_unmanaged_projects_pins_offer_no_move(cx: &mut TestAppContext) {
        let (window, _page, emitted) = mount(cx, pins(), AnnotationMoves::default());
        for id in ["41", "42", "browser-ann-1-2", "43"] {
            assert!(!shown(cx, window, &format!("ann-move-{id}")), "{id}");
        }
        assert!(emitted.borrow().is_empty());
    }

    /// A managed project whose environment id is unknown (or a draft) disables every move.
    #[gpui_kit::test]
    fn an_unknown_environment_disables_every_move(cx: &mut TestAppContext) {
        let (window, page, emitted) = mount(
            cx,
            pins(),
            AnnotationMoves::unavailable("This environment has not reported its id yet."),
        );
        assert!(shown(cx, window, "ann-move-41"));
        click_id(cx, window, "ann-move-41");
        assert_eq!(state(cx, &page, |a| a.moving.clone()), None);
        assert!(emitted.borrow().is_empty());
    }
}
