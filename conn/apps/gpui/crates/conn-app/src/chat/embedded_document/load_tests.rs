//! How an HTML page's card loads, fails and is retried, against a scripted CEF host: the real
//! surface and its real page view, without Chromium.

use std::cell::RefCell;
use std::rc::Rc;

use conn_panel_browser::isolated_surface::TestViewOpener;
use conn_web::host_runtime::testing::{LoadFrame, ScriptedHost};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, TestAppContext};

use super::*;

const SIGNED: &str = "http://127.0.0.1:9/api/assets/synthetic-signature/document.html";
const SECRET: &str = "synthetic-signature";
const CARD: &str = "chat.embedded-document.item-1";
const FAILED: &str = "Unable to load Chart";

type Host = Rc<RefCell<ScriptedHost>>;

/// Makes every view in the test a page of the returned host.
fn scripted_host(cx: &mut TestAppContext) -> Host {
    // The host answers scripts on threads of its own.
    cx.executor().allow_parking();
    let host = Host::default();
    let opener = host.clone();
    cx.update(|cx| {
        gpui_kit::init(cx);
        cx.set_global(TestViewOpener(Rc::new(move |_, _| {
            Ok(opener.borrow_mut().open())
        })));
    });
    host
}

/// Shows the persisted page of a completed turn, as opening its thread does.
fn mount(cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<EmbeddedDocumentCard>) {
    let theme = conn_theme::theme_by_id("dark-ocean").expect("a built-in theme");
    let tokens = Tokens::derive(&theme);
    let facts = EmbeddedDocumentFacts {
        thread_id: "thread-1".into(),
        item_id: "item-1".into(),
        title: "Chart".into(),
        document: json!({ "attachmentId": "page-1", "title": "Chart", "height": 635 }),
        is_mcp: false,
        tool_input: None,
        tool_result: None,
    };
    let (window, card) = cx.update(|cx| {
        gpui_kit::open_window(Default::default(), cx, move |window, cx| {
            cx.new(|cx| EmbeddedDocumentCard::new(facts, tokens, None, window, cx))
        })
        .expect("a window")
    });
    settle(cx, window);
    (window, card)
}

fn settle(cx: &mut TestAppContext, window: AnyWindowHandle) {
    for _ in 0..3 {
        cx.update_window(window, |_, window, cx| window.render_frame(cx))
            .expect("a window");
        cx.run_until_parked();
    }
}

fn state(cx: &mut TestAppContext, card: &Entity<EmbeddedDocumentCard>) -> DocState {
    cx.run_until_parked();
    cx.read(|cx| card.read(cx).state.clone())
}

/// Waits for `wanted`: a script's answer crosses real threads on its way to the card.
fn until(cx: &mut TestAppContext, card: &Entity<EmbeddedDocumentCard>, wanted: &DocState) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while state(cx, card) != *wanted {
        assert!(Instant::now() < deadline, "never {wanted:?}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn failed() -> DocState {
    DocState::Failed(FAILED.to_owned())
}

/// The server's answer to the card's current request for a signed URL.
fn mint(cx: &mut TestAppContext, card: &Entity<EmbeddedDocumentCard>) {
    let generation = cx.read(|cx| card.read(cx).mint_generation);
    mint_as(cx, card, generation);
}

fn mint_as(cx: &mut TestAppContext, card: &Entity<EmbeddedDocumentCard>, generation: u64) {
    let url = url::Url::parse(SIGNED).expect("a url");
    cx.update(|cx| card.update(cx, |card, cx| card.finish_mint(generation, Ok(url), cx)));
    cx.run_until_parked();
}

fn surface(cx: &TestAppContext, card: &Entity<EmbeddedDocumentCard>) -> Entity<IsolatedSurface> {
    cx.read(|cx| card.read(cx).surface.clone())
}

/// The address and origin of the card's host page.
fn host_page(cx: &TestAppContext, card: &Entity<EmbeddedDocumentCard>) -> (String, String) {
    let surface = surface(cx, card);
    cx.read(|cx| surface.read(cx).host_page_for_test())
        .expect("a host page")
}

fn emit(cx: &mut TestAppContext, surface: &Entity<IsolatedSurface>, event: SurfaceEvent) {
    cx.update(|cx| surface.update(cx, |_, cx| cx.emit(event)));
    cx.run_until_parked();
}

/// The host page reports the frame's load, which an error page has too.
fn frame_load() -> SurfaceEvent {
    SurfaceEvent::Message(json!({ "t": "load", "n": 1 }))
}

/// The document's own script reports its laid out height.
fn document_height() -> SurfaceEvent {
    document_height_of(640)
}

fn document_height_of(height: u32) -> SurfaceEvent {
    SurfaceEvent::Message(json!({ "t": "msg", "d": {
        "jsonrpc": "2.0",
        "method": "ui/notifications/size-changed",
        "params": { "height": height },
    } }))
}

/// Runs the script that hands the page its URL, and checks what it hands over.
fn hand_over(host: &Host, origin: &str) {
    let mut host = host.borrow_mut();
    let script = host.next_script();
    assert_eq!(script.origin, origin, "only the card's host page gets it");
    assert!(
        script.source.contains(SIGNED) && script.source.contains(FRAME_SANDBOX),
        "the signed page, in the sandboxed frame"
    );
    host.answer(&script, None);
}

/// Takes a fresh attempt all the way to a page on screen.
fn show(cx: &mut TestAppContext, host: &Host, card: &Entity<EmbeddedDocumentCard>) {
    let (url, origin) = host_page(cx, card);
    host.borrow_mut().commit(&url, &origin);
    host.borrow_mut().load(&url, 200);
    mint(cx, card);
    hand_over(host, &origin);
    let surface = surface(cx, card);
    emit(cx, &surface, frame_load());
    emit(cx, &surface, document_height());
    assert_eq!(state(cx, card), DocState::Ready);
}

fn retry(cx: &mut TestAppContext, window: AnyWindowHandle) {
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.click(format!("{CARD}.retry"), cx);
    })
    .expect("a window");
    settle(cx, window);
}

fn offers_retry(cx: &mut TestAppContext, window: AnyWindowHandle) -> bool {
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.try_find(format!("{CARD}.retry")).is_some()
    })
    .expect("a window")
}

#[gpui_kit::test]
fn embedded_html_displays_after_host_commit_and_remount(cx: &mut TestAppContext) {
    let host = scripted_host(cx);
    #[derive(Clone, Copy, Debug)]
    enum First {
        Url,
        Host,
        /// Chromium reports the host page's load before its commit.
        LoadBeforeCommit,
    }
    // Every round mounts the card anew from the persisted attachment, as reopening does.
    for first in [First::Url, First::Host, First::LoadBeforeCommit] {
        let (window, card) = mount(cx);
        let (url, origin) = host_page(cx, &card);
        assert_eq!(state(cx, &card), DocState::Minting, "{first:?}");
        match first {
            First::Url => {
                mint(cx, &card);
                host.borrow_mut().commit(&url, &origin);
                host.borrow_mut().load(&url, 200);
            }
            First::Host => {
                host.borrow_mut().commit(&url, &origin);
                host.borrow_mut().load(&url, 200);
                cx.run_until_parked();
                mint(cx, &card);
            }
            First::LoadBeforeCommit => {
                mint(cx, &card);
                host.borrow_mut().load(&url, 200);
                cx.run_until_parked();
                assert!(cx.read(|cx| card.read(cx).applied), "handed over early");
                host.borrow_mut().commit(&url, &origin);
            }
        }
        cx.run_until_parked();
        hand_over(&host, &origin);
        assert_eq!(state(cx, &card), DocState::Loading, "{first:?}: dispatched");
        let surface = surface(cx, &card);
        emit(cx, &surface, frame_load());
        assert_eq!(
            state(cx, &card),
            DocState::Loading,
            "{first:?}: a frame's load is no proof of the page in it"
        );
        emit(cx, &surface, document_height());
        assert_eq!(state(cx, &card), DocState::Ready, "{first:?}");
        cx.executor().advance_clock(LOAD_LIMIT * 2);
        assert_eq!(state(cx, &card), DocState::Ready, "{first:?}: it stays");
        assert!(!offers_retry(cx, window), "{first:?}");
        cx.update_window(window, |_, window, _| window.remove_window())
            .expect("a window");
        cx.run_until_parked();
    }
}

#[gpui_kit::test]
fn embedded_html_drawn_out_of_its_flow_shows_at_its_published_height(cx: &mut TestAppContext) {
    let host = scripted_host(cx);
    let (window, card) = mount(cx);
    let (url, origin) = host_page(cx, &card);
    host.borrow_mut().commit(&url, &origin);
    host.borrow_mut().load(&url, 200);
    mint(cx, &card);
    hand_over(&host, &origin);
    let surface = surface(cx, &card);
    let frame_height = |cx: &mut TestAppContext| cx.read(|cx| card.read(cx).frame_height());
    emit(cx, &surface, frame_load());
    assert_eq!(state(cx, &card), DocState::Loading, "a bare frame load");
    // A fixed chart in a page without padding: the root element is 0 tall.
    emit(cx, &surface, document_height_of(0));
    assert_eq!(state(cx, &card), DocState::Ready);
    assert_eq!(frame_height(cx), 635.0, "the published height");
    cx.executor().advance_clock(LOAD_LIMIT * 2);
    assert_eq!(state(cx, &card), DocState::Ready);
    assert!(!offers_retry(cx, window));
    // A real measurement still fits the frame, and a later 0 does not undo it.
    emit(cx, &surface, document_height_of(700));
    emit(cx, &surface, document_height_of(0));
    assert_eq!(frame_height(cx), 700.0);
}

#[gpui_kit::test]
fn embedded_html_failure_retry_ignores_stale_events(cx: &mut TestAppContext) {
    let host = scripted_host(cx);
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Fault {
        NoMintResult,
        HostNeverCommits,
        ScriptThrows,
        NoDocument,
        HostLoadRefused,
        HostHttpError,
        Crash,
        CrashAfterReady,
    }
    for fault in [
        Fault::NoMintResult,
        Fault::HostNeverCommits,
        Fault::ScriptThrows,
        Fault::NoDocument,
        Fault::HostLoadRefused,
        Fault::HostHttpError,
        Fault::Crash,
        Fault::CrashAfterReady,
    ] {
        let (window, card) = mount(cx);
        let (url, origin) = host_page(cx, &card);
        let old_surface = surface(cx, &card);
        let old_mint = cx.read(|cx| card.read(cx).mint_generation);
        let mut stalls = false;
        match fault {
            Fault::NoMintResult => {
                host.borrow_mut().commit(&url, &origin);
                host.borrow_mut().load(&url, 200);
                stalls = true;
            }
            Fault::HostNeverCommits => {
                mint(cx, &card);
                host.borrow_mut().load(&url, 200);
                stalls = true;
            }
            Fault::ScriptThrows => {
                mint(cx, &card);
                host.borrow_mut().commit(&url, &origin);
                host.borrow_mut().load(&url, 200);
                cx.run_until_parked();
                let script = host.borrow_mut().next_script();
                let exception = format!("Uncaught TypeError at {SIGNED}");
                host.borrow_mut().answer(&script, Some(&exception));
            }
            Fault::NoDocument => {
                host.borrow_mut().commit(&url, &origin);
                host.borrow_mut().load(&url, 200);
                cx.run_until_parked();
                mint(cx, &card);
                hand_over(&host, &origin);
                // The frame shows an error page: it loads, and no document answers.
                emit(cx, &old_surface, frame_load());
                stalls = true;
            }
            Fault::HostLoadRefused => {
                mint(cx, &card);
                host.borrow_mut().refuse_load(&url, LoadFrame::Main);
            }
            Fault::HostHttpError => {
                mint(cx, &card);
                host.borrow_mut().commit(&url, &origin);
                host.borrow_mut().load(&url, 404);
            }
            Fault::Crash => {
                mint(cx, &card);
                host.borrow_mut().crash();
            }
            Fault::CrashAfterReady => {
                show(cx, &host, &card);
                host.borrow_mut().crash();
            }
        }
        if stalls {
            cx.executor().advance_clock(LOAD_LIMIT / 2);
            assert!(
                matches!(state(cx, &card), DocState::Minting | DocState::Loading),
                "{fault:?}: still within the limit"
            );
            cx.executor().advance_clock(LOAD_LIMIT);
        }
        until(cx, &card, &failed());
        let shown = cx.read(|cx| format!("{:?}", card.read(cx)));
        assert!(
            shown.contains(FAILED) && !shown.contains(SECRET) && !shown.contains("TypeError"),
            "{fault:?}: {shown}"
        );
        // What was still on its way cannot revive the failed card.
        mint_as(cx, &card, old_mint);
        emit(cx, &old_surface, document_height());
        assert_eq!(state(cx, &card), failed(), "{fault:?}");

        assert!(offers_retry(cx, window), "{fault:?}");
        retry(cx, window);
        assert_eq!(state(cx, &card), DocState::Minting, "{fault:?}");
        let stale = |cx: &mut TestAppContext| {
            mint_as(cx, &card, old_mint);
            emit(
                cx,
                &old_surface,
                SurfaceEvent::PageLoaded { url: url.clone() },
            );
            emit(cx, &old_surface, document_height());
            emit(
                cx,
                &old_surface,
                SurfaceEvent::LoadFailed(conn_web::PageFailure::Http {
                    url: url.clone(),
                    status: 500,
                }),
            );
        };
        stale(cx);
        assert_eq!(state(cx, &card), DocState::Minting, "{fault:?}: stale");
        show(cx, &host, &card);
        stale(cx);
        // A frame of the page itself may fail without failing the page.
        host.borrow_mut()
            .refuse_load("https://ads.test/frame", LoadFrame::Child);
        cx.executor().advance_clock(LOAD_LIMIT * 2);
        assert_eq!(state(cx, &card), DocState::Ready, "{fault:?}: retried");
        assert!(!offers_retry(cx, window), "{fault:?}");
        cx.update_window(window, |_, window, _| window.remove_window())
            .expect("a window");
        cx.run_until_parked();
    }
}
