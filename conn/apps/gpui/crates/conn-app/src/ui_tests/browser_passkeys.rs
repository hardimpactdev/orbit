//! Passkeys in the Browser panel, through a real `BrowserPanel` in the mounted app. The page
//! shim's console messages are fed in as the bridge would deliver them, and Vault is a stand-in:
//! no test reaches the real one.

use gpui_kit::Context;
use serde_json::{Value, json};

use super::*;
use crate::panels::BrowserPanelHandle;

type Page = gpui_kit::WeakEntity<BrowserPanelHandle>;

const URL: &str = "https://login.example/signin";
const GET: &str = "passkey-get";
const OPTIONS: &str = r#"{"publicKey":{"challenge":"AAAAAAAAAAAAAAAAAAAAAA"}}"#;
const HANG: &str = r#"{"publicKey":{"hang":true}}"#;

/// The mounted app with a browser tab on an HTTPS page whose document has started, so the browser
/// has made its token.
fn open_page(cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<ConnMacApp>, Page) {
    // The ceremony runs on a Tokio thread and comes back to the panel.
    cx.executor().allow_parking();
    let (window, app) = mount_two_thread_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_thread("thread-selected", cx);
            app.open_browser_tab(URL.into(), false, cx);
        })
    });
    render_frames(cx, window);
    let id = cx
        .update(|cx| app.read(cx).right_panel_tabs().browser_ids().last())
        .expect("a browser tab is open");
    let page = cx
        .update(|cx| app.read(cx).browser_weak_for_test(id, cx))
        .expect("the shown tab has a browser");
    goto(cx, &page, URL);
    (window, app, page)
}

/// A new document, as the browser reports it: its callback makes the token, then the panel hears
/// the load start.
fn goto(cx: &mut TestAppContext, page: &Page, url: &str) -> Option<String> {
    with_page(cx, page, |panel, cx| {
        let script = panel.document_start_for_test(url);
        panel.load_start_for_test(cx);
        panel.commit_url_for_test(url, cx);
        script
    })
}

fn with_page<R>(
    cx: &mut TestAppContext,
    page: &Page,
    f: impl FnOnce(&mut BrowserPanelHandle, &mut Context<'_, BrowserPanelHandle>) -> R,
) -> R {
    cx.update(|cx| page.upgrade().expect("the page is alive").update(cx, f))
}

fn token(cx: &mut TestAppContext, page: &Page) -> String {
    with_page(cx, page, |panel, _| panel.passkey_token_for_test()).expect("the page has a token")
}

/// What the shim sends for an explicit ceremony.
fn request(token: &str, id: &str, mode: &str, options: &str) -> Value {
    json!({
        "type": "passkey", "token": token, "op": "start", "id": id, "mode": mode, "options": options,
    })
}

fn send(cx: &mut TestAppContext, page: &Page, message: &Value) {
    with_page(cx, page, |panel, cx| {
        panel.passkey_message_for_test(message, cx);
    });
}

fn start(cx: &mut TestAppContext, page: &Page, token: &str, id: &str, options: &str) {
    send(cx, page, &request(token, id, GET, options));
}

/// What the shim sends when a login page asks with `mediation: "conditional"` as it loads.
fn offer(cx: &mut TestAppContext, page: &Page, token: &str, id: &str, options: &str) {
    let mut message = request(token, id, GET, options);
    message["conditional"] = json!(true);
    send(cx, page, &message);
}

fn abort(cx: &mut TestAppContext, page: &Page, token: &str, id: &str) {
    let message = json!({"type": "passkey", "token": token, "op": "abort", "id": id});
    send(cx, page, &message);
}

/// Whether the tab holds a ceremony or an offer, in the toolbar or not.
fn held(cx: &mut TestAppContext, page: &Page) -> bool {
    with_page(cx, page, |panel, _| panel.passkey_held_for_test())
}

/// Waits until `running` of the Vault calls that started are still open.
fn vault_runs(cx: &mut TestAppContext, page: &Page, started: usize, running: usize) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let calls = |cx: &mut TestAppContext| {
        with_page(cx, page, |panel, _| panel.passkey_vault_calls_for_test())
    };
    while calls(cx) != (started, running) && std::time::Instant::now() < deadline {
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(calls(cx), (started, running), "Vault calls started, open");
}

fn replies(cx: &mut TestAppContext, page: &Page) -> Vec<String> {
    with_page(cx, page, |panel, _| panel.passkey_replies_for_test())
}

fn waiting(cx: &mut TestAppContext, page: &Page) -> bool {
    with_page(cx, page, |panel, _| panel.passkey_waiting_for_test())
}

/// Pumps the executor until the ceremony (off-thread) has come back to the panel.
fn settle(cx: &mut TestAppContext, page: &Page, count: usize) -> Vec<String> {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        cx.run_until_parked();
        let replies = replies(cx, page);
        if replies.len() >= count {
            return replies;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    replies(cx, page)
}

/// Gives a task time to answer that should not.
fn linger(cx: &mut TestAppContext) {
    for _ in 0..5 {
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[gpui_kit::test]
fn the_top_frame_gets_a_credential_for_the_browsers_address(cx: &mut TestAppContext) {
    let (_window, _app, page) = open_page(cx);
    let token = token(cx, &page);
    start(cx, &page, &token, "r-1", OPTIONS);
    assert!(waiting(cx, &page), "Vault is being waited for");
    let replies = settle(cx, &page, 1);
    // The credential names the URL the browser holds: the message carried none.
    assert_eq!(
        replies,
        vec![format!(r#"r-1:ok:{{"mode":"passkey-get","url":"{URL}"}}"#)]
    );
    assert!(!waiting(cx, &page));
}

#[gpui_kit::test]
fn a_request_without_the_pages_token_is_a_security_error(cx: &mut TestAppContext) {
    let (_window, _app, page) = open_page(cx);
    // A subframe cannot read the token: whatever it sends is refused, and nothing starts.
    start(cx, &page, "guess", "r-1", OPTIONS);
    assert!(!waiting(cx, &page));
    assert_eq!(replies(cx, &page), vec!["r-1:SecurityError"]);
}

#[gpui_kit::test]
fn the_old_pages_token_stops_working_on_a_new_page(cx: &mut TestAppContext) {
    let (_window, _app, page) = open_page(cx);
    let old = token(cx, &page);
    goto(cx, &page, "https://other.example/");
    let new = token(cx, &page);
    assert_ne!(old, new);
    start(cx, &page, &old, "r-1", OPTIONS);
    assert_eq!(replies(cx, &page), vec!["r-1:SecurityError"]);
    start(cx, &page, &new, "r-2", OPTIONS);
    let replies = settle(cx, &page, 2);
    assert!(
        replies[1].starts_with(r#"r-2:ok:{"mode":"passkey-get","url":"https://other.example/"#),
        "{replies:?}"
    );
}

#[gpui_kit::test]
fn a_page_that_is_not_https_is_a_security_error(cx: &mut TestAppContext) {
    let (_window, _app, page) = open_page(cx);
    let old = token(cx, &page);
    // No shim and no token for a page that is not HTTPS.
    assert_eq!(goto(cx, &page, "http://plain.example/"), None);
    assert_eq!(
        with_page(cx, &page, |panel, _| panel.passkey_token_for_test()),
        None
    );
    start(cx, &page, &old, "r-1", OPTIONS);
    start(cx, &page, "anything", "r-2", OPTIONS);
    assert_eq!(
        replies(cx, &page),
        vec!["r-1:SecurityError", "r-2:SecurityError"]
    );
    assert!(!waiting(cx, &page));
}

#[gpui_kit::test]
fn the_shim_is_made_only_for_https_pages(cx: &mut TestAppContext) {
    let (_window, _app, page) = open_page(cx);
    let script = goto(cx, &page, URL).expect("an HTTPS page gets the shim");
    assert!(script.contains(&format!("\"{}\"", token(cx, &page))));
    for url in ["http://plain.example/", "about:blank", "file:///tmp/x.html"] {
        assert_eq!(goto(cx, &page, url), None, "{url}");
    }
}

#[gpui_kit::test]
fn a_tab_runs_one_ceremony_at_a_time(cx: &mut TestAppContext) {
    let (_window, _app, page) = open_page(cx);
    let token = token(cx, &page);
    start(cx, &page, &token, "r-1", HANG);
    start(cx, &page, &token, "r-2", OPTIONS);
    // The second is refused at once, and the first keeps waiting.
    assert_eq!(replies(cx, &page), vec!["r-2:NotAllowedError"]);
    assert!(waiting(cx, &page));
}

#[gpui_kit::test]
fn the_page_can_withdraw_its_request(cx: &mut TestAppContext) {
    let (_window, _app, page) = open_page(cx);
    let token = token(cx, &page);
    start(cx, &page, &token, "r-1", HANG);
    // Another request's id, or a subframe's token, cancels nothing.
    abort(cx, &page, &token, "other");
    abort(cx, &page, "guess", "r-1");
    assert!(waiting(cx, &page));
    abort(cx, &page, &token, "r-1");
    assert!(!waiting(cx, &page));
    linger(cx);
    assert!(replies(cx, &page).is_empty(), "the page gave up: no answer");
    // The slot is free.
    start(cx, &page, &token, "r-2", OPTIONS);
    assert_eq!(settle(cx, &page, 1).len(), 1);
}

#[gpui_kit::test]
fn a_new_page_ends_the_ceremony_of_the_old_one(cx: &mut TestAppContext) {
    let (_window, _app, page) = open_page(cx);
    let token = token(cx, &page);
    start(cx, &page, &token, "r-1", HANG);
    assert!(waiting(cx, &page));
    goto(cx, &page, "https://next.example/");
    assert!(!waiting(cx, &page));
    linger(cx);
    assert!(replies(cx, &page).is_empty());
}

#[gpui_kit::test]
fn vault_errors_reach_the_page_by_name(cx: &mut TestAppContext) {
    let (_window, _app, page) = open_page(cx);
    let token = token(cx, &page);
    for (n, name) in [
        "InvalidStateError",
        "SecurityError",
        "NotSupportedError",
        "NotAllowedError",
        "SomethingNew",
    ]
    .into_iter()
    .enumerate()
    {
        let options = format!(r#"{{"publicKey":{{"error":"{name}"}}}}"#);
        start(cx, &page, &token, &format!("r-{n}"), &options);
        let replies = settle(cx, &page, n + 1);
        let expected = if name == "SomethingNew" {
            "NotAllowedError"
        } else {
            name
        };
        assert_eq!(replies[n], format!("r-{n}:{expected}"));
        assert!(!waiting(cx, &page));
    }
}

#[gpui_kit::test]
fn a_request_vault_cannot_take_is_refused_before_it_starts(cx: &mut TestAppContext) {
    let (_window, _app, page) = open_page(cx);
    let token = token(cx, &page);
    send(
        cx,
        &page,
        &request(&token, "r-1", "passkey-delete", OPTIONS),
    );
    send(cx, &page, &request(&token, "r-2", GET, ""));
    send(cx, &page, &request(&token, "bad id", GET, OPTIONS));
    assert_eq!(
        replies(cx, &page),
        vec!["r-1:NotSupportedError", "r-2:NotSupportedError"]
    );
    assert!(!waiting(cx, &page));
}

// Conditional sign-in: a login page (as Moneybird's) asks as it loads, before anyone does anything.

const NO_MATCH: &str = r#"{"publicKey":{"error":"NotAllowedError"}}"#;
const DRAFT: &str = "A draft I am still typing";
const COPIED: &str = "something I copied";

/// What a passive offer must leave as it was.
#[derive(Debug, PartialEq)]
struct Desk {
    focus: Option<gpui_kit::FocusHandle>,
    caret: std::ops::Range<usize>,
    draft: String,
    clipboard: Option<String>,
    thread: Option<String>,
    toolbar_waits: bool,
}

fn desk(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    app: &Entity<ConnMacApp>,
    page: &Page,
) -> Desk {
    render_frames(cx, window);
    let toolbar_waits = labelled(cx, window, "Waiting for Vault");
    assert_eq!(toolbar_waits, waiting(cx, page));
    let focus = cx
        .update_window(window, |_, window, cx| window.focused(cx))
        .expect("the window is open");
    cx.read(|cx| {
        let composer = app.read(cx).chat_for_test().read(cx).composer_for_test();
        let composer = composer.read(cx);
        Desk {
            focus,
            caret: composer.selected_range_for_test(cx),
            draft: composer.draft_text_for_test(cx),
            clipboard: cx.read_from_clipboard().and_then(|item| item.text()),
            thread: app.read(cx).selected_thread_for_test().map(str::to_owned),
            toolbar_waits,
        }
    })
}

/// [`open_page`], with someone typing in the composer beside the page and text on the clipboard.
fn open_page_while_typing(
    cx: &mut TestAppContext,
) -> (AnyWindowHandle, Entity<ConnMacApp>, Page, Desk) {
    let (window, app, page) = open_page(cx);
    cx.update(|cx| {
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(COPIED.to_owned()));
    });
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    let composer = cx.read(|cx| chat.read(cx).composer_for_test());
    let _ = cx.update_window(window, |_, window, cx| {
        chat.update(cx, |chat, cx| chat.focus_composer(window, cx));
        composer.update(cx, |c, cx| c.set_text_for_test(DRAFT, window, cx));
        window.render_frame(cx);
    });
    let before = desk(cx, window, &app, &page);
    assert!(before.focus.is_some(), "the composer has the keyboard");
    assert_eq!(before.draft, DRAFT);
    assert_eq!(before.clipboard.as_deref(), Some(COPIED));
    assert_eq!(before.thread.as_deref(), Some("thread-selected"));
    assert!(!before.toolbar_waits);
    (window, app, page, before)
}

#[gpui_kit::test]
fn a_conditional_match_signs_in_and_disturbs_nothing(cx: &mut TestAppContext) {
    let (window, app, page, before) = open_page_while_typing(cx);
    let token = token(cx, &page);
    offer(cx, &page, &token, "c-1", HANG);
    vault_runs(cx, &page, 1, 1);
    assert_eq!(desk(cx, window, &app, &page), before, "while Vault offers");

    offer(cx, &page, &token, "c-2", OPTIONS);
    let replies = settle(cx, &page, 1);
    // Vault was told that the request is conditional, and the older offer got no answer.
    assert_eq!(replies.len(), 1, "{replies:?}");
    let credential = replies[0].strip_prefix("c-2:ok:").expect("a credential");
    assert_eq!(
        serde_json::from_str::<Value>(credential).expect("JSON"),
        json!({"mode": GET, "url": URL, "conditional": true})
    );
    vault_runs(cx, &page, 2, 0);
    assert!(!held(cx, &page));
    assert_eq!(desk(cx, window, &app, &page), before, "after the match");
}

#[gpui_kit::test]
fn a_conditional_request_without_a_match_is_silent(cx: &mut TestAppContext) {
    let (window, app, page, before) = open_page_while_typing(cx);
    let token = token(cx, &page);
    offer(cx, &page, &token, "c-1", NO_MATCH);
    assert!(!waiting(cx, &page));
    // The shim keeps the page's promise pending on this name.
    assert_eq!(settle(cx, &page, 1), vec!["c-1:NotAllowedError"]);
    assert!(!held(cx, &page));
    assert_eq!(desk(cx, window, &app, &page), before);
}

#[gpui_kit::test]
fn an_explicit_sign_in_takes_the_place_of_a_conditional_offer(cx: &mut TestAppContext) {
    let (window, app, page, before) = open_page_while_typing(cx);
    let token = token(cx, &page);
    offer(cx, &page, &token, "c-1", HANG);
    vault_runs(cx, &page, 1, 1);
    // The gate alone does it: this page sent no abort first.
    start(cx, &page, &token, "r-1", HANG);
    vault_runs(cx, &page, 2, 1);
    assert!(waiting(cx, &page), "the toolbar shows the explicit one");
    render_frames(cx, window);
    assert!(labelled(cx, window, "Waiting for Vault"));

    // An offer that comes now is declined and leaves the ceremony alone.
    offer(cx, &page, &token, "c-2", OPTIONS);
    assert_eq!(replies(cx, &page), vec!["c-2:NotAllowedError"]);
    vault_runs(cx, &page, 2, 1);
    assert!(waiting(cx, &page));

    abort(cx, &page, &token, "r-1");
    offer(cx, &page, &token, "c-3", HANG);
    start(cx, &page, &token, "r-2", OPTIONS);
    let replies = settle(cx, &page, 2);
    assert_eq!(
        replies[1],
        format!(r#"r-2:ok:{{"mode":"passkey-get","url":"{URL}"}}"#)
    );
    linger(cx);
    assert_eq!(
        self::replies(cx, &page).len(),
        2,
        "the lost offers stay silent"
    );
    assert!(!held(cx, &page));
    assert_eq!(desk(cx, window, &app, &page), before);
}

/// Every way an offer ends without an answer. The toolbar never showed it, and still its call to
/// Vault stops.
#[gpui_kit::test]
fn a_conditional_offer_ends_with_its_page(cx: &mut TestAppContext) {
    type End = fn(&mut TestAppContext, &Page, &str);
    let ends: [(&str, End); 4] = [
        ("navigation", |cx, page, _| {
            goto(cx, page, "https://next.example/");
            goto(cx, page, URL);
        }),
        ("load start", |cx, page, _| {
            with_page(cx, page, |panel, cx| panel.load_start_for_test(cx));
        }),
        ("hide", |cx, page, _| {
            with_page(cx, page, |panel, cx| panel.set_visible(false, cx));
        }),
        ("abort", |cx, page, token| abort(cx, page, token, "c-1")),
    ];
    let (window, app, page, before) = open_page_while_typing(cx);
    for (n, (what, end)) in ends.into_iter().enumerate() {
        let token = token(cx, &page);
        offer(cx, &page, &token, "c-1", HANG);
        vault_runs(cx, &page, n + 1, 1);
        assert!(held(cx, &page), "{what}");
        assert!(!waiting(cx, &page), "{what}");
        end(cx, &page, &token);
        assert!(!held(cx, &page), "{what}");
        vault_runs(cx, &page, n + 1, 0);
        with_page(cx, &page, |panel, cx| panel.set_visible(true, cx));
        assert_eq!(desk(cx, window, &app, &page), before, "{what}");
    }
    linger(cx);
    assert!(replies(cx, &page).is_empty(), "nobody is left to answer");
}

#[gpui_kit::test]
fn closing_the_tab_ends_a_conditional_offer(cx: &mut TestAppContext) {
    let (window, app, page) = open_page(cx);
    let token = token(cx, &page);
    offer(cx, &page, &token, "c-1", HANG);
    vault_runs(cx, &page, 1, 1);
    let calls = with_page(cx, &page, |panel, _| panel.passkey_vault_for_test());
    let id = cx
        .update(|cx| app.read(cx).right_panel_tabs().browser_ids().last())
        .expect("a browser tab is open");
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.close_right_panel_tab(&conn_state::PanelSurface::Browser(id), cx);
        });
    });
    render_frames(cx, window);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while calls.in_flight() > 0 && std::time::Instant::now() < deadline {
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!((calls.in_flight(), calls.dropped()), (0, 1));
}

/// Hiding the panel ends offers only: a person is still at Vault's own panel for the other kind.
#[gpui_kit::test]
fn a_hidden_panel_offers_nothing_and_keeps_an_explicit_ceremony(cx: &mut TestAppContext) {
    let (_window, _app, page) = open_page(cx);
    let token = token(cx, &page);
    start(cx, &page, &token, "r-1", HANG);
    vault_runs(cx, &page, 1, 1);
    with_page(cx, &page, |panel, cx| panel.set_visible(false, cx));
    assert!(waiting(cx, &page));
    abort(cx, &page, &token, "r-1");
    vault_runs(cx, &page, 1, 0);
    offer(cx, &page, &token, "c-1", OPTIONS);
    assert_eq!(replies(cx, &page), vec!["c-1:NotAllowedError"]);
    vault_runs(cx, &page, 1, 0);
}

#[gpui_kit::test]
fn a_conditional_request_passes_every_check_an_explicit_one_does(cx: &mut TestAppContext) {
    let (_window, _app, page) = open_page(cx);
    let old = token(cx, &page);
    // A subframe has no token.
    offer(cx, &page, "guess", "c-1", OPTIONS);
    // There is no conditional creation.
    let mut create = request(&old, "c-2", "passkey-create", OPTIONS);
    create["conditional"] = json!(true);
    send(cx, &page, &create);
    // A flag that is not a boolean is no message of the shim's.
    for bad in [json!("true"), json!(1), Value::Null, json!({})] {
        let mut message = request(&old, "c-3", GET, OPTIONS);
        message["conditional"] = bad;
        send(cx, &page, &message);
    }
    // The page before this one, and a page that is not HTTPS.
    goto(cx, &page, "https://other.example/");
    offer(cx, &page, &old, "c-4", OPTIONS);
    let current = token(cx, &page);
    goto(cx, &page, "http://plain.example/");
    offer(cx, &page, &current, "c-5", OPTIONS);
    linger(cx);
    assert_eq!(
        replies(cx, &page),
        vec![
            "c-1:SecurityError",
            "c-2:NotSupportedError",
            "c-4:SecurityError",
            "c-5:SecurityError",
        ]
    );
    vault_runs(cx, &page, 0, 0);
}
