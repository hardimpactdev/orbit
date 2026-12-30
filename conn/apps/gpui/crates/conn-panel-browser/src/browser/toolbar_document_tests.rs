//! Which document the Orbit bar under the page belongs to, against a scripted CEF host: the real
//! panel and its real page view, on both Browser paths, without Chromium.
#![expect(
    clippy::expect_used,
    reason = "a failed step is an assertion of the test"
)]

use std::cell::RefCell;
use std::rc::Rc;

use conn_web::host_runtime::testing::ScriptedHost;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, Bounds, TestAppContext, WindowOptions};

use super::*;
use crate::declarative_browser::{DeclarativeBrowserPanel, set_test_enabled};
use crate::isolated_surface::TestViewOpener;

const ORIGIN: &str = "http://bridged.test";
const FIRST: &str = "http://bridged.test/first";
const PLAIN: &str = "http://bridged.test/plain";
/// `{"request_id":"doc","profiler":{}}`, as a page with the bridge answers.
const HEADER: &str = "eyJyZXF1ZXN0X2lkIjoiZG9jIiwicHJvZmlsZXIiOnt9fQ==";

/// When the host reports a document's commit, beside its load. Chromium was seen to end a fast
/// load, such as one from its cache, before the renderer reports the commit (`live_cef`).
#[derive(Clone, Copy, Debug)]
enum Commit {
    First,
    AfterStart,
    Last,
}

struct Tab {
    window: AnyWindowHandle,
    page: Entity<BrowserPanel>,
    host: Rc<RefCell<ScriptedHost>>,
}

impl Tab {
    /// A tab restored on `url`, as at launch, once its page's view is there.
    fn restored(cx: &mut TestAppContext, declarative: bool, url: &str) -> Self {
        // Without a child process: the panel draws its own toolbar and the page.
        let _mode = set_test_enabled(Some(declarative));
        cx.executor().allow_parking();
        let host = Rc::new(RefCell::new(ScriptedHost::default()));
        let opener = host.clone();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_global(TestViewOpener(Rc::new(move |_, _| {
                Ok(opener.borrow_mut().open())
            })));
        });
        let tokens = crate::shots::tokens_for("dark-ocean");
        cx.update(|cx| conn_ui::theme::apply_kit_theme(&tokens, cx));
        let (window, page) = if declarative {
            let (window, panel) = cx.update(|cx| {
                gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                    cx.new(|cx| {
                        DeclarativeBrowserPanel::new(tokens, Default::default(), window, cx)
                    })
                })
                .expect("a window")
            });
            let tab: conn_state::BrowserTabId = 1;
            cx.update_window(window, |_, window, cx| {
                panel.update(cx, |panel, cx| {
                    panel.set_visible(true, cx);
                    panel.queue_tab_url(tab, url.to_owned(), Navigation::Restore, cx);
                    panel.select_tab(tab, "", Some(window), cx);
                });
            })
            .expect("a window");
            let page = cx
                .read(|cx| panel.read(cx).browser_handle_for_test(tab))
                .and_then(|page| page.upgrade())
                .expect("the tab's page");
            (window, page)
        } else {
            let (window, page) = cx.update(|cx| {
                gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                    cx.new(|cx| BrowserPanel::new(tokens, Default::default(), window, cx))
                })
                .expect("a window")
            });
            cx.update(|cx| {
                page.update(cx, |page, cx| {
                    page.restore(url, cx);
                    page.set_visible(true, cx);
                });
            });
            (window, page)
        };
        let tab = Self { window, page, host };
        tab.draw(cx);
        assert!(
            cx.read(|cx| tab.page.read(cx).view.borrow().is_some()),
            "declarative {declarative}: the page has a view"
        );
        tab
    }

    fn draw(&self, cx: &mut TestAppContext) {
        for _ in 0..3 {
            cx.update_window(self.window, |_, window, cx| window.render_frame(cx))
                .expect("a window");
            cx.run_until_parked();
        }
    }

    /// The host loads `url`, whose page has the bridge or not, and reports its commit at
    /// `commit_at`. The panel takes each report before the next one comes.
    fn load(&self, cx: &mut TestAppContext, url: &str, bridged: bool, commit_at: Commit) {
        type Step = fn(&mut ScriptedHost, &str);
        let commit: Step = |host, url| host.commit(url, ORIGIN);
        let start: Step = |host, url| host.start_load(url);
        let end: Step = |host, url| host.end_load(url, 200);
        self.host
            .borrow_mut()
            .respond(url, bridged.then_some(HEADER));
        for step in match commit_at {
            Commit::First => [commit, start, end],
            Commit::AfterStart => [start, commit, end],
            Commit::Last => [start, end, commit],
        } {
            step(&mut self.host.borrow_mut(), url);
            cx.run_until_parked();
        }
    }

    /// The page takes its scripts until its bridge is in, which reports once: it has no inline
    /// data. Then nothing is on its way.
    fn announce(&self, cx: &mut TestAppContext, url: &str) {
        loop {
            let mut host = self.host.borrow_mut();
            let script = host.next_script();
            host.answer(&script, None);
            if script.source.contains("reportLaravelToolbarPage")
                && script.document == host.document()
            {
                let told = format!("window.__CONN_DOCUMENT__ = {};", script.document.0);
                assert!(
                    script.source.starts_with(&told),
                    "the bridge knows its document"
                );
                host.console(&report("ready", None, url, script.document));
                break;
            }
        }
        cx.run_until_parked();
    }

    fn visit(&self, cx: &mut TestAppContext, url: &str, bridged: bool, commit_at: Commit) {
        self.load(cx, url, bridged, commit_at);
        self.announce(cx, url);
    }

    /// The bar as drawn, and the page area.
    fn shown(&self, cx: &mut TestAppContext) -> (bool, Bounds<Pixels>) {
        self.draw(cx);
        cx.update_window(self.window, |_, window, _| {
            (
                window.try_find("laravel-toolbar-bar").is_some(),
                window.find("browser-page-viewport").bounds(),
            )
        })
        .expect("a window")
    }
}

/// What the bridge in `document` writes to the console.
fn report(kind: &str, data: Option<serde_json::Value>, url: &str, document: DocumentId) -> String {
    let message = serde_json::json!({
        "type": "laravelToolbar", "kind": kind, "data": data, "url": url, "document": document,
    });
    format!("{OVERLAY_RPC_PREFIX}{message}")
}

const COMMITS: [Commit; 3] = [Commit::Last, Commit::AfterStart, Commit::First];

/// However a page with the bridge is reached, and in whichever order the host reports it, it has
/// its bar. A page without the bridge in between has none, and its whole area.
#[gpui_kit::test]
fn every_way_to_a_bridged_page_shows_its_bar(cx: &mut TestAppContext) {
    for declarative in [false, true] {
        for commit in COMMITS {
            let case = format!("declarative {declarative}, commit {commit:?}");
            // Launch: the tab comes back on the page, on a view that was blank until now.
            let tab = Tab::restored(cx, declarative, FIRST);
            let full = tab.shown(cx).1;
            tab.visit(cx, FIRST, true, commit);
            let (bar, docked) = tab.shown(cx);
            assert!(bar, "{case}: restored");
            assert_eq!(full.bottom() - docked.bottom(), px(chrome::BAR_HEIGHT_PX));

            // A step in history and a link are the same to the host: a new document each.
            for way in ["back", "forward", "link", "reload"] {
                tab.visit(cx, PLAIN, false, commit);
                assert_eq!(
                    tab.shown(cx),
                    (false, full),
                    "{case}: no strip before {way}"
                );
                tab.visit(cx, FIRST, true, commit);
                assert_eq!(tab.shown(cx), (true, docked), "{case}: {way}");
            }

            // Loaded while another thread shows: its bar is there once it is back.
            tab.visit(cx, PLAIN, false, commit);
            cx.update(|cx| tab.page.update(cx, |page, cx| page.set_visible(false, cx)));
            tab.load(cx, FIRST, true, commit);
            cx.update(|cx| tab.page.update(cx, |page, cx| page.set_visible(true, cx)));
            tab.announce(cx, FIRST);
            assert_eq!(tab.shown(cx), (true, docked), "{case}: thread switch");
        }
    }
}

/// What a document still says once the next one started is about a page that is gone, before the
/// next one commits and after.
#[gpui_kit::test]
fn a_late_report_of_the_first_document_never_brings_its_bar_back(cx: &mut TestAppContext) {
    let data = || Some(serde_json::json!({ "request_id": "doc", "profiler": {} }));
    for declarative in [false, true] {
        let tab = Tab::restored(cx, declarative, FIRST);
        let full = tab.shown(cx).1;
        tab.visit(cx, FIRST, true, Commit::Last);
        assert!(tab.shown(cx).0);
        let first = tab.host.borrow().document();
        let late = |cx: &mut TestAppContext, when: &str| {
            for kind in ["page", "update", "ready"] {
                let line = report(kind, data(), FIRST, first);
                tab.host.borrow_mut().console(&line);
                cx.run_until_parked();
                assert_eq!(tab.shown(cx), (false, full), "{declarative}: {kind} {when}");
            }
        };
        // To another address, and a reload that comes back without the bridge.
        for next in [PLAIN, FIRST] {
            tab.host.borrow_mut().respond(next, None);
            tab.host.borrow_mut().start_load(next);
            late(cx, "after the next started");
            tab.host.borrow_mut().end_load(next, 200);
            tab.host.borrow_mut().commit(next, ORIGIN);
            late(cx, "after it committed");
            tab.announce(cx, next);
            late(cx, "after it reported");
        }
        // The document that is there now still gets its own.
        tab.visit(cx, FIRST, true, Commit::Last);
        assert!(tab.shown(cx).0, "{declarative}");
    }
}

/// The Vault logins hang over a pinned panel of the bar: a press on them is theirs, and one on the
/// panel beside them only closes them.
#[gpui_kit::test]
fn the_vault_logins_lie_above_a_pinned_panel_of_the_bar(cx: &mut TestAppContext) {
    use gpui_kit::test::TestEventExt as _;
    for declarative in [false, true] {
        let tab = Tab::restored(cx, declarative, FIRST);
        tab.visit(cx, FIRST, true, Commit::Last);
        tab.draw(cx);
        cx.update_window(tab.window, |_, w, cx| {
            w.click("laravel-toolbar-item-timings", cx);
        })
        .expect("a window");
        cx.update(|cx| {
            let bar = tab.page.read(cx).laravel_toolbar();
            bar.update(cx, |bar, cx| bar.fill_page_for_test(cx));
        });
        let sheet = |cx: &mut TestAppContext| {
            tab.draw(cx);
            cx.update_window(tab.window, |_, w, _| {
                w.find("laravel-toolbar-sheet").bounds()
            })
            .expect("a window")
        };
        let pinned = sheet(cx);
        // Both are on the header that resizes the panel: under the list, and beside it.
        let on_list = gpui_kit::point(pinned.right() - px(150.0), pinned.top() + px(20.0));
        let beside = gpui_kit::point(pinned.left() + px(40.0), pinned.top() + px(20.0));
        for (at, stays) in [(on_list, true), (beside, false)] {
            cx.update(|cx| {
                tab.page.update(cx, |page, cx| {
                    page.vault_logins.open = true;
                    cx.notify();
                });
            });
            tab.draw(cx);
            cx.update_window(tab.window, |_, w, cx| {
                w.pointer_move(at, None, cx);
                w.pointer_down(at, MouseButton::Left, cx);
                w.render_frame(cx);
                let to = at + gpui_kit::point(px(0.0), px(60.0));
                w.pointer_move(to, Some(MouseButton::Left), cx);
                w.render_frame(cx);
            })
            .expect("a window");
            assert_eq!(sheet(cx), pinned, "{declarative}: the panel did not act");
            let open = cx.read(|cx| tab.page.read(cx).vault_logins.open);
            assert_eq!(open, stays, "{declarative}");
        }
    }
}

/// A page's `prompt()` waits for its answer above the Vault logins and a pinned panel.
#[gpui_kit::test]
fn a_page_prompt_lies_above_the_vault_logins(cx: &mut TestAppContext) {
    let tab = Tab::restored(cx, false, FIRST);
    tab.visit(cx, FIRST, true, Commit::Last);
    tab.draw(cx);
    cx.update_window(tab.window, |_, w, cx| {
        w.click("laravel-toolbar-item-timings", cx);
        tab.page.update(cx, |page, cx| {
            page.laravel_toolbar
                .update(cx, |bar, cx| bar.fill_page_for_test(cx));
            page.vault_logins.open = true;
            page.open_prompt_for_test("Name?", w, cx);
            cx.notify();
        });
    })
    .expect("a window");
    tab.draw(cx);
    // In a small window the prompt, at the page's centre, reaches the logins at its top.
    cx.simulate_window_resize(tab.window, gpui_kit::size(px(420.0), px(150.0)));
    tab.draw(cx);
    cx.update_window(tab.window, |_, w, cx| {
        let cancel = w.find("browser.prompt.cancel").bounds();
        let vault = w.find("browser-vault-popover").bounds();
        assert!(vault.contains(&cancel.center()), "{cancel:?} {vault:?}");
        w.click("browser.prompt.cancel", cx);
    })
    .expect("a window");
    assert!(
        cx.read(|cx| tab.page.read(cx).prompt_dialog.is_none()),
        "answered"
    );
}

/// The visible prompt owns the pointer: its words and its padding keep a press from the pinned
/// panel they cover, and from the page. Its field and its buttons work, and what it covered works
/// again once it is answered.
#[gpui_kit::test]
fn a_page_prompt_keeps_presses_from_what_it_covers(cx: &mut TestAppContext) {
    use gpui_kit::test::TestEventExt as _;
    // Long enough that its words lie over the panel's header and its first button at once.
    let message = "Which name goes on the order? ".repeat(12);
    for declarative in [false, true] {
        let case = format!("declarative {declarative}");
        let tab = Tab::restored(cx, declarative, FIRST);
        tab.visit(cx, FIRST, true, Commit::Last);
        cx.simulate_window_resize(tab.window, gpui_kit::size(px(360.0), px(800.0)));
        let dir = tempfile::tempdir().expect("a directory");
        let saved = dir.path().join("height.json");
        let bar = cx.read(|cx| tab.page.read(cx).laravel_toolbar());
        cx.update(|cx| {
            bar.update(cx, |bar, _| bar.save_height_in_for_test(saved.clone()));
        });
        let step = |cx: &mut TestAppContext,
                    then: &mut dyn FnMut(&mut Window, &mut gpui_kit::App)| {
            tab.draw(cx);
            cx.update_window(tab.window, |_, w, cx| then(w, cx))
                .expect("a window");
            tab.draw(cx);
        };
        let ask = |cx: &mut TestAppContext| {
            step(cx, &mut |w, cx| {
                tab.page
                    .update(cx, |page, cx| page.open_prompt_for_test(&message, w, cx));
            });
        };
        let drag = |cx: &mut TestAppContext, from: Point<Pixels>, by: Pixels| {
            step(cx, &mut |w, cx| {
                let to = from + gpui_kit::point(px(0.0), by);
                w.pointer_move(from, None, cx);
                w.pointer_down(from, MouseButton::Left, cx);
                w.render_frame(cx);
                w.pointer_move(to, Some(MouseButton::Left), cx);
                w.render_frame(cx);
                w.pointer_up(to, MouseButton::Left, cx);
            });
        };
        let click = |cx: &mut TestAppContext, at: Point<Pixels>| {
            step(cx, &mut |w, cx| {
                w.pointer_move(at, None, cx);
                w.pointer_down(at, MouseButton::Left, cx);
                w.pointer_up(at, MouseButton::Left, cx);
            });
        };
        // The panel's place, and its button's place and words, which change once it acts. It asks
        // no Hub here: the thread has no environment.
        let panel = |cx: &mut TestAppContext| {
            tab.draw(cx);
            cx.update_window(tab.window, |_, w, _| {
                let load = w.find("laravel-toolbar-orbit-load");
                (
                    w.find("laravel-toolbar-sheet").bounds(),
                    load.bounds().center(),
                    load.label().map(ToOwned::to_owned),
                )
            })
            .expect("a window")
        };
        let pinned = |cx: &mut TestAppContext| cx.read(|cx| bar.read(cx).pinned_for_test());
        let downs = |cx: &mut TestAppContext| {
            cx.read(|cx| {
                let sent = tab.page.read(cx).sent_pointer_for_test();
                sent.iter().filter(|(kind, ..)| *kind == "down").count()
            })
        };

        step(cx, &mut |w, cx| w.click("laravel-toolbar-item-orbit", cx));
        // Its header goes under the prompt's first words.
        ask(cx);
        let mut words = Bounds::default();
        step(cx, &mut |w, _| words = w.find("browser.prompt").bounds());
        step(cx, &mut |w, cx| w.click("browser.prompt.cancel", cx));
        let header = |sheet: Bounds<Pixels>| sheet.origin + gpui_kit::point(px(200.0), px(20.0));
        let from = header(panel(cx).0);
        drag(cx, from, words.top() + px(50.0) - from.y);
        std::fs::remove_file(&saved).expect("a drag saves the height");
        let covered = panel(cx);
        let (sheet, load, says) = covered.clone();
        let header = header(sheet);

        ask(cx);
        step(cx, &mut |w, _| {
            let card = w.find("browser.prompt").bounds();
            let field = w.find("browser.prompt.cancel").bounds().top() - px(48.0);
            for at in [header, load] {
                assert!(
                    card.contains(&at) && at.y < field,
                    "{case}: {at:?} in {card:?}"
                );
            }
        });
        let before = downs(cx);
        for at in [header, load] {
            drag(cx, at, px(40.0));
            assert_eq!(panel(cx), covered, "{case}: a drag on the prompt");
            click(cx, at);
            assert_eq!(panel(cx), covered, "{case}: a click on the prompt");
        }
        // Its padding too, which covers the page beside the panel's band.
        let mut padding = gpui_kit::point(px(0.0), px(0.0));
        step(cx, &mut |w, _| {
            padding = w.find("browser.prompt").bounds().origin + gpui_kit::point(px(6.0), px(6.0));
        });
        click(cx, padding);
        assert!(!saved.exists(), "{case}: no height is saved");
        assert_eq!(pinned(cx), Some(conn_panel_web_toolbar::PanelId::Orbit));
        assert_eq!(downs(cx), before, "{case}: nor does the page get a press");

        // Its field takes the keyboard, and its buttons answer.
        let text =
            |cx: &mut TestAppContext| cx.read(|cx| tab.page.read(cx).prompt_text_for_test(cx));
        assert_eq!(text(cx).as_deref(), Some(""), "{case}: still asked");
        step(cx, &mut |w, cx| {
            // The field stands between the words and the buttons.
            let cancel = w.find("browser.prompt.cancel").bounds();
            let field = cancel.origin - gpui_kit::point(px(60.0), px(24.0));
            w.pointer_move(field, None, cx);
            w.pointer_down(field, MouseButton::Left, cx);
            w.pointer_up(field, MouseButton::Left, cx);
            w.input("Ada", cx);
        });
        assert_eq!(text(cx).as_deref(), Some("Ada"), "{case}");
        step(cx, &mut |w, cx| w.click("browser.prompt.ok", cx));
        assert_eq!(text(cx), None, "{case}: OK answers");
        ask(cx);
        step(cx, &mut |w, cx| w.click("browser.prompt.cancel", cx));
        assert_eq!(text(cx), None, "{case}: Cancel answers");
        assert_eq!(
            panel(cx),
            covered,
            "{case}: the panel under them did not act"
        );

        // What the prompt covered works again.
        click(cx, load);
        assert_ne!(panel(cx).2, says, "{case}: the button acts");
        drag(cx, header, px(40.0));
        assert_eq!(
            panel(cx).0.top(),
            sheet.top() + px(40.0),
            "{case}: the header"
        );
        assert!(saved.exists(), "{case}: and its height is saved");
    }
}

/// A resize belongs to the panel's header from its press to its release, wherever the pointer is:
/// let go over a prompt, it ends there with the height it has, and nothing after changes that.
#[gpui_kit::test]
fn a_resize_released_over_a_page_prompt_ends_there(cx: &mut TestAppContext) {
    use gpui_kit::test::TestEventExt as _;
    let message = "Which name goes on the order? ".repeat(12);
    for declarative in [false, true] {
        let case = format!("declarative {declarative}");
        let tab = Tab::restored(cx, declarative, FIRST);
        tab.visit(cx, FIRST, true, Commit::Last);
        cx.simulate_window_resize(tab.window, gpui_kit::size(px(360.0), px(800.0)));
        let dir = tempfile::tempdir().expect("a directory");
        let file = dir.path().join("height.json");
        let saved = || std::fs::read_to_string(&file).ok();
        let bar = cx.read(|cx| tab.page.read(cx).laravel_toolbar());
        let step = |cx: &mut TestAppContext,
                    then: &mut dyn FnMut(&mut Window, &mut gpui_kit::App)| {
            tab.draw(cx);
            cx.update_window(tab.window, |_, w, cx| then(w, cx))
                .expect("a window");
            tab.draw(cx);
        };
        let hover = |cx: &mut TestAppContext, at: Point<Pixels>, held: Option<MouseButton>| {
            step(cx, &mut |w, cx| w.pointer_move(at, held, cx));
        };
        step(cx, &mut |w, cx| w.click("laravel-toolbar-item-orbit", cx));
        cx.update(|cx| {
            bar.update(cx, |bar, cx| {
                bar.save_height_in_for_test(file.clone());
                bar.fill_page_for_test(cx);
            });
        });
        step(cx, &mut |w, cx| {
            tab.page
                .update(cx, |page, cx| page.open_prompt_for_test(&message, w, cx));
        });
        let places = |cx: &mut TestAppContext| {
            tab.draw(cx);
            cx.update_window(tab.window, |_, w, _| {
                (
                    w.find("laravel-toolbar-sheet").bounds(),
                    w.find("browser.prompt").bounds(),
                )
            })
            .expect("a window")
        };
        let (sheet, card) = places(cx);
        let header = sheet.origin + gpui_kit::point(px(200.0), px(20.0));
        assert!(
            header.y < card.top(),
            "{case}: {header:?} is above {card:?}"
        );
        let words = gpui_kit::point(header.x, card.top() + px(60.0));
        let above = gpui_kit::point(header.x, card.top() - px(20.0));

        // The resize starts, and follows the pointer out of the header and onto the prompt.
        step(cx, &mut |w, cx| {
            w.pointer_move(header, None, cx);
            w.pointer_down(header, MouseButton::Left, cx);
        });
        hover(cx, above, Some(MouseButton::Left));
        assert_eq!(
            places(cx).0.top(),
            sheet.top() + (above.y - header.y),
            "{case}: it started"
        );
        hover(cx, words, Some(MouseButton::Left));
        assert_eq!(saved(), None, "{case}: nothing is saved before the release");
        step(cx, &mut |w, cx| w.pointer_up(words, MouseButton::Left, cx));
        let height = saved();
        assert!(
            height.is_some(),
            "{case}: the release over the prompt ends it"
        );
        let lower = places(cx);
        assert_eq!(
            lower.0.top(),
            sheet.top() + (words.y - header.y),
            "{case}: it followed"
        );
        assert_eq!(lower.1, card, "{case}: the prompt stays");

        // No button is held: the panel stays, and another click saves nothing.
        let elsewhere = gpui_kit::point(px(20.0), above.y);
        for at in [above, header, elsewhere, words] {
            hover(cx, at, None);
            assert_eq!(places(cx), lower, "{case}: {at:?} with no button");
        }
        for at in [elsewhere, words] {
            step(cx, &mut |w, cx| {
                w.pointer_move(at, None, cx);
                w.pointer_down(at, MouseButton::Left, cx);
                w.pointer_up(at, MouseButton::Left, cx);
            });
            assert_eq!(places(cx), lower, "{case}: a click at {at:?}");
            assert_eq!(saved(), height, "{case}: a click at {at:?}");
        }
        let pinned = cx.read(|cx| bar.read(cx).pinned_for_test());
        assert_eq!(
            pinned,
            Some(conn_panel_web_toolbar::PanelId::Orbit),
            "{case}"
        );
        let asked = cx.read(|cx| tab.page.read(cx).prompt_text_for_test(cx));
        assert_eq!(asked.as_deref(), Some(""), "{case}: the prompt still waits");
    }
}
