//! Web panels whose page fails to load: the error state and its Retry, readiness while the page
//! has not loaded, late callbacks, and the Browser tab's error view that shares the component.
//!
//! Failures arrive as stamped load reports through the surface, the same state change
//! Chromium's callbacks make in the app.

use std::sync::Arc;
use std::time::Duration;

use conn_preview_driver::{Cdp, CdpFuture, EventListener, Subscription};
use conn_state::RightPanelTab;
use conn_web::{LoadError, LoadSignal};
use gpui_kit::AppContext as _;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, Entity, Role, TestAppContext};
use serde_json::json;

use crate::app::ConnMacApp;
use crate::panels::BrowserPanelHandle;
use crate::panels::addons::{API_CLIENT_ADDON_ID, set_test_panels_dir};
use crate::panels::web_panel::{
    TestPanelPages, ToolCallContextScope, WebPanelContext, WebPanelHost,
};

use super::{kitchen_sink_shell, mount_app, open_thread_browser, render_frames};

const VIEW: &str = "web-panel-load-error-api-addon";
const RETRY: &str = "web-panel-load-error-retry-api-addon";
pub(super) const BROWSER_VIEW: &str = "browser-load-error";
pub(super) const BROWSER_RETRY: &str = "browser-load-error-retry";

/// A page whose tools answer at once.
pub(super) struct AnsweringPage;
impl Cdp for AnsweringPage {
    fn send(&self, _: &str, _: serde_json::Value) -> CdpFuture {
        Box::pin(async { Ok(json!({ "result": { "value": "pong" } })) })
    }
    fn on_event(&self, _: EventListener) -> Subscription {
        Subscription::new(|| {})
    }
}

/// The profile fetch registering the API Client at a loopback address, so its page address
/// carries bridge credentials.
fn loopback_api_registration() -> crate::orbit_sync::OrbitFetchResult {
    crate::orbit_sync::tests::panel_fetch(
        1,
        2,
        json!([{
            "id": API_CLIENT_ADDON_ID, "driver": "orbit", "url": "http://127.0.0.1:5173/",
            "capabilities": ["api.send"]
        }]),
    )
}

/// Shows the API Client panel registered at a loopback address, a page whose address carries
/// bridge credentials, on the selected thread.
fn mount_api_panel(
    cx: &mut TestAppContext,
) -> (AnyWindowHandle, Entity<ConnMacApp>, Entity<WebPanelHost>) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.learn_primary_environment_for_test("env-a", cx);
            app.select_thread("thread-selected", cx);
            app.apply_orbit_profile_fetch_for_test(loopback_api_registration(), cx);
            app.add_right_panel_tab(RightPanelTab::Addon(API_CLIENT_ADDON_ID.into()), cx);
        });
    });
    render_frames(cx, window);
    let host = cx.read(|cx| {
        let app = app.read(cx);
        let owner = app.panel_owner_for_test("thread-selected");
        app.right_panel_for_test()
            .read(cx)
            .owner_addon_host_for_test(&owner, API_CLIENT_ADDON_ID)
            .expect("the API Client panel is mounted")
    });
    (window, app, host)
}

pub(super) fn net_failure(url: &str, code: i32) -> LoadSignal {
    LoadSignal::Failed {
        error: LoadError {
            url: url.to_owned(),
            code,
            text: String::new(),
        },
        main_frame: true,
    }
}

fn finished(url: &str, status: i32) -> LoadSignal {
    LoadSignal::Finished {
        url: url.to_owned(),
        status,
    }
}

pub(super) fn deliver(cx: &mut TestAppContext, host: &Entity<WebPanelHost>, signal: LoadSignal) {
    cx.update(|cx| host.update(cx, |host, cx| host.load_report_for_test(signal, cx)));
    cx.run_until_parked();
}

/// A main-frame load that succeeds: a document starts and finishes with 200.
pub(super) fn load(cx: &mut TestAppContext, host: &Entity<WebPanelHost>, url: &str) {
    deliver(cx, host, LoadSignal::Started);
    deliver(cx, host, finished(url, 200));
}

/// The error view's accessible label and description, when it is shown.
pub(super) fn shown_error(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    id: &'static str,
) -> Option<(String, String)> {
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        w.try_find(id).map(|view| {
            (
                view.label().unwrap_or_default().to_owned(),
                view.description().unwrap_or_default().to_owned(),
            )
        })
    })
    .expect("window")
}

fn assert_retry_is_accessible(cx: &mut TestAppContext, window: AnyWindowHandle, id: &'static str) {
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        let retry = w.find(id);
        assert_eq!(retry.role(), Some(Role::Button));
        assert_eq!(retry.label(), Some("Retry"));
        assert!(retry.visible(), "Retry is on screen");
    })
    .expect("window");
}

/// Moves keyboard focus with Tab until it reaches `id`, then presses `key` there.
fn press_by_keyboard(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    id: &'static str,
    key: &str,
) {
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        let mut reached = false;
        for _ in 0..400 {
            w.focus_next(cx);
            w.render_frame(cx);
            if w.find(id).focused() == Some(true) {
                reached = true;
                break;
            }
        }
        assert!(reached, "keyboard focus never reached {id}");
        w.press(key, cx);
    })
    .expect("window");
    cx.run_until_parked();
}

fn click(cx: &mut TestAppContext, window: AnyWindowHandle, id: &'static str) {
    cx.update_window(window, |_, w, cx| w.click(id, cx))
        .expect("window");
    cx.run_until_parked();
}

#[gpui_kit::test]
fn a_panel_page_that_fails_to_load_shows_why_and_retries(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().expect("temp dir");
    let _user = set_test_panels_dir(temp.path().join("user-panels"));
    let (window, _app, host) = mount_api_panel(cx);
    let address = cx.read(|cx| host.read(cx).resting_url());
    let token = cx
        .read(|cx| host.read(cx).bridge_for_test())
        .map(|(_, token)| token)
        .expect("the API Client holds the bridge");
    assert!(address.starts_with("http://127.0.0.1:"), "{address}");
    assert!(
        !address.contains("token="),
        "the shown address is public: {address}"
    );
    // The address Chromium reports for a loopback panel carries its credentials.
    let failing = format!("{address}?bridge=x&token={token}");
    let host_part = address
        .trim_start_matches("http://")
        .split('/')
        .next()
        .unwrap_or_default()
        .to_owned();

    struct Case {
        name: &'static str,
        signals: Vec<LoadSignal>,
        message: String,
        detail: &'static str,
        keyboard: Option<&'static str>,
    }
    let cases = [
        Case {
            name: "connection refused",
            signals: vec![net_failure(&failing, -102)],
            message: format!("{host_part} refused to connect."),
            detail: "ERR_CONNECTION_REFUSED",
            keyboard: Some("enter"),
        },
        Case {
            name: "name not resolved",
            signals: vec![net_failure(&failing, -105)],
            message: format!("{host_part}’s server could not be found."),
            detail: "ERR_NAME_NOT_RESOLVED",
            keyboard: None,
        },
        Case {
            name: "certificate error",
            signals: vec![net_failure(&failing, -201)],
            message: format!("The certificate of {host_part} is not valid."),
            detail: "ERR_CERT_DATE_INVALID",
            keyboard: Some("space"),
        },
        Case {
            name: "HTTP 404",
            signals: vec![LoadSignal::Started, finished(&failing, 404)],
            message: format!("The page at {host_part} was not found."),
            detail: "HTTP 404",
            keyboard: None,
        },
        Case {
            name: "HTTP 500",
            signals: vec![LoadSignal::Started, finished(&failing, 500)],
            message: format!("{host_part} had a problem and could not show the page."),
            detail: "HTTP 500",
            keyboard: Some("enter"),
        },
    ];

    for case in cases {
        let name = case.name;
        assert_eq!(
            shown_error(cx, window, VIEW),
            None,
            "{name}: no error before"
        );
        for signal in case.signals {
            deliver(cx, &host, signal);
        }
        let (label, description) =
            shown_error(cx, window, VIEW).unwrap_or_else(|| panic!("{name}: the error shows"));
        assert!(label.ends_with(" failed to load"), "{name}: {label}");
        assert!(description.contains(&case.message), "{name}: {description}");
        assert!(description.contains(case.detail), "{name}: {description}");
        assert!(description.contains(&address), "{name}: {description}");
        assert!(
            !description.contains("token") && !description.contains(&token),
            "{name}: the shown address carries no credentials: {description}"
        );
        let failure = cx.read(|cx| host.read(cx).load_failure().cloned());
        assert_eq!(failure.map(|f| f.message()), Some(case.message.clone()));
        assert_retry_is_accessible(cx, window, RETRY);

        let reloads = cx.read(|cx| host.read(cx).reloads_for_test());
        match case.keyboard {
            Some(key) => press_by_keyboard(cx, window, RETRY, key),
            None => click(cx, window, RETRY),
        }
        assert_eq!(
            cx.read(|cx| host.read(cx).reloads_for_test()),
            reloads + 1,
            "{name}: Retry reloads the configured address"
        );
        assert!(
            shown_error(cx, window, VIEW).is_some(),
            "{name}: the error stays until the page answers"
        );

        load(cx, &host, &failing);
        assert_eq!(
            shown_error(cx, window, VIEW),
            None,
            "{name}: a load clears it"
        );
        assert!(cx.read(|cx| host.read(cx).load_failure().is_none()));
    }

    // A cancelled or replaced navigation is not a failure, and neither is a sub-frame's.
    deliver(cx, &host, net_failure(&failing, -3));
    assert_eq!(shown_error(cx, window, VIEW), None, "cancelled navigation");
    deliver(
        cx,
        &host,
        LoadSignal::Failed {
            error: LoadError {
                url: "https://ads.test/frame".to_owned(),
                code: -105,
                text: String::new(),
            },
            main_frame: false,
        },
    );
    assert_eq!(shown_error(cx, window, VIEW), None, "sub-frame failure");
    assert!(cx.read(|cx| host.read(cx).load_failure().is_none()));
}

#[gpui_kit::test]
async fn a_failed_page_gets_no_bridge_context_or_tool_calls_until_a_retry_loads(
    cx: &mut TestAppContext,
) {
    cx.executor().allow_parking();
    let temp = tempfile::tempdir().expect("temp dir");
    let _user = set_test_panels_dir(temp.path().join("user-panels"));
    cx.update(|cx| {
        cx.set_global(TestPanelPages {
            make_page: |_| Arc::new(AnsweringPage),
            loaded: false,
        });
    });
    let (window, _app, host) = mount_api_panel(cx);
    let address = cx.read(|cx| host.read(cx).resting_url());

    // Loaded and ready: the page receives the bridge, theme and context.
    load(cx, &host, &address);
    let delivered = cx.read(|cx| host.read(cx).take_deliveries_for_test());
    for what in ["bridge", "theme", "context"] {
        assert!(delivered.contains(&what), "{what} on load: {delivered:?}");
    }

    // Its next main-frame navigation fails before the page commits.
    deliver(cx, &host, net_failure(&address, -102));
    assert!(shown_error(cx, window, VIEW).is_some());
    let reply = cx.update(|cx| {
        host.update(cx, |host, cx| {
            host.invoke_tool_with(
                "ping",
                json!({}),
                Duration::from_secs(30),
                ToolCallContextScope::Any,
                cx,
            )
        })
    });
    cx.update(|cx| {
        host.update(cx, |host, cx| {
            host.set_context(
                WebPanelContext {
                    owner_key: "another-owner".to_owned(),
                    thread_id: Some("thread-other".to_owned()),
                    ..WebPanelContext::default()
                },
                cx,
            );
            let light = conn_theme::theme_by_id("conn-light").expect("the Light theme");
            host.set_tokens(conn_theme::Tokens::derive(&light), cx);
        });
    });
    cx.run_until_parked();
    cx.read(|cx| {
        let host = host.read(cx);
        assert_eq!(host.pending_tool_calls_for_test(), 1, "the call waits");
        assert_eq!(
            host.take_deliveries_for_test(),
            Vec::<&str>::new(),
            "a failed page gets no bridge, theme or context"
        );
    });

    // Callbacks of the failed attempt that arrive after Retry change nothing.
    let late: Vec<_> = cx.read(|cx| {
        let host = host.read(cx);
        vec![
            host.stamp_load_report_for_test(LoadSignal::Started, cx),
            host.stamp_load_report_for_test(finished(&address, 200), cx),
        ]
    });
    click(cx, window, RETRY);
    assert_eq!(cx.read(|cx| host.read(cx).reloads_for_test()), 1);
    for report in late {
        cx.update(|cx| host.update(cx, |host, cx| host.deliver_load_report_for_test(report, cx)));
        cx.run_until_parked();
    }
    assert!(
        shown_error(cx, window, VIEW).is_some(),
        "a late callback keeps the error"
    );
    cx.read(|cx| {
        let host = host.read(cx);
        assert!(host.load_failure().is_some());
        assert_eq!(
            host.pending_tool_calls_for_test(),
            1,
            "a late callback releases nothing"
        );
        assert_eq!(host.take_deliveries_for_test(), Vec::<&str>::new());
    });

    // The retried page loads: delivery resumes and the queued call runs.
    load(cx, &host, &address);
    assert_eq!(shown_error(cx, window, VIEW), None);
    cx.read(|cx| {
        let host = host.read(cx);
        let delivered = host.take_deliveries_for_test();
        for what in ["bridge", "theme", "context"] {
            assert!(
                delivered.contains(&what),
                "{what} after Retry: {delivered:?}"
            );
        }
        assert_eq!(host.pending_tool_calls_for_test(), 0);
    });
    let answer = reply.await.expect("the call finishes");
    assert_eq!(answer, Ok(json!("pong")));
    cx.update(|cx| cx.remove_global::<TestPanelPages>());
}

#[gpui_kit::test]
fn the_browser_tab_error_view_keeps_its_retry_after_the_view_is_shared(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| app.update(cx, |app, cx| app.set_shell(kitchen_sink_shell(), cx)));
    let (_, page) = open_thread_browser(cx, window, &app, "thread-selected");
    let url = "https://site.test/page";
    let with_page = |cx: &mut TestAppContext,
                     f: &dyn Fn(
        &mut BrowserPanelHandle,
        &mut gpui_kit::Context<'_, BrowserPanelHandle>,
    )| {
        cx.update(|cx| {
            page.upgrade()
                .expect("the page is alive")
                .update(cx, |panel, cx| f(panel, cx));
        });
        cx.run_until_parked();
    };
    with_page(cx, &|panel, cx| panel.commit_url_for_test(url, cx));
    with_page(cx, &|panel, cx| {
        panel.set_load_error_for_test(
            Some(LoadError {
                url: url.to_owned(),
                code: -105,
                text: "ERR_NAME_NOT_RESOLVED".to_owned(),
            }),
            cx,
        );
    });

    let (label, description) = shown_error(cx, window, BROWSER_VIEW).expect("the error shows");
    assert_eq!(label, "Page failed to load");
    assert_eq!(
        description, "site.test’s server could not be found. (ERR_NAME_NOT_RESOLVED)",
        "the Browser shows no address line: its address bar has it"
    );
    assert_retry_is_accessible(cx, window, BROWSER_RETRY);
    click(cx, window, BROWSER_RETRY);
    press_by_keyboard(cx, window, BROWSER_RETRY, "enter");
    let retries = cx.read(|cx| {
        page.upgrade()
            .expect("the page is alive")
            .read(cx)
            .retries_for_test()
            .to_vec()
    });
    assert_eq!(
        retries,
        vec![url.to_owned(), url.to_owned()],
        "Retry loads the failed address"
    );

    with_page(cx, &|panel, cx| panel.set_load_error_for_test(None, cx));
    assert_eq!(shown_error(cx, window, BROWSER_VIEW), None);
}

/// Renders the panel error state offscreen in Dark Ocean and Light for a refused connection, an
/// HTTP 404 and a certificate error, with Retry focused by keyboard in the last. It opens no
/// window on screen and takes no focus.
///
/// `CONN_LOAD_ERROR_SHOTS_DIR=<dir> cargo test -p conn-app render_panel_load_error_screenshots -- --ignored`
#[cfg(target_os = "macos")]
#[test]
#[ignore = "writes PNGs; set CONN_LOAD_ERROR_SHOTS_DIR"]
fn render_panel_load_error_screenshots() {
    use crate::panels::shots;
    let Some(dir) = std::env::var_os("CONN_LOAD_ERROR_SHOTS_DIR") else {
        return;
    };
    let dir = std::path::Path::new(&dir);
    std::fs::create_dir_all(dir).expect("an output folder");
    let temp = tempfile::tempdir().expect("temp dir");
    let _user = set_test_panels_dir(temp.path().join("user-panels"));
    for (theme_id, theme_label) in [("dark-ocean", "dark"), ("conn-light", "light")] {
        for (case, keyboard) in [("refused", false), ("404", false), ("certificate", true)] {
            let mut ctx = super::headless_shot_context();
            let theme = conn_theme::theme_by_id(theme_id).expect("a built-in theme");
            let tokens = conn_theme::Tokens::derive(&theme);
            let (window, app) = shots::open(
                &mut ctx,
                &tokens.clone(),
                (1100.0, 520.0),
                move |window, cx| ConnMacApp::new(theme.id, tokens, None, window, cx),
            );
            ctx.update(|cx| {
                app.update(cx, |app, cx| {
                    app.set_shell(kitchen_sink_shell(), cx);
                    app.learn_primary_environment_for_test("env-a", cx);
                    app.select_thread("thread-selected", cx);
                    app.apply_orbit_profile_fetch_for_test(loopback_api_registration(), cx);
                    app.add_right_panel_tab(RightPanelTab::Addon(API_CLIENT_ADDON_ID.into()), cx);
                });
            });
            ctx.run_until_parked();
            ctx.update_window(window, |_, w, cx| w.render_frame(cx))
                .expect("a frame");
            let host = ctx.update(|cx| {
                let app = app.read(cx);
                let owner = app.panel_owner_for_test("thread-selected");
                app.right_panel_for_test()
                    .read(cx)
                    .owner_addon_host_for_test(&owner, API_CLIENT_ADDON_ID)
                    .expect("the API Client panel is mounted")
            });
            let url = ctx.update(|cx| host.read(cx).resting_url());
            let signals = match case {
                "refused" => vec![net_failure(&url, -102)],
                "404" => vec![LoadSignal::Started, finished(&url, 404)],
                _ => vec![net_failure(&url, -201)],
            };
            for signal in signals {
                ctx.update(|cx| host.update(cx, |host, cx| host.load_report_for_test(signal, cx)));
            }
            ctx.run_until_parked();
            if keyboard {
                ctx.update_window(window, |_, w, cx| {
                    w.render_frame(cx);
                    for _ in 0..400 {
                        w.focus_next(cx);
                        w.render_frame(cx);
                        if w.find(RETRY).focused() == Some(true) {
                            break;
                        }
                    }
                })
                .expect("a frame");
            }
            for _ in 0..3 {
                ctx.update_window(window, |_, w, cx| w.render_frame(cx))
                    .expect("a frame");
                ctx.run_until_parked();
            }
            let image = ctx.capture_screenshot(window).expect("a screenshot");
            image
                .save(dir.join(format!("panel-error-{case}-{theme_label}.png")))
                .expect("a saved PNG");
        }
    }
}
