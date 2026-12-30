//! Draft rows: discard and undo, menus, and drafts saved across restarts.

use conn_state::ThreadState;
use gpui_kit::test::{TestEventExt as _, TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{AppContext as _, MouseButton, TestAppContext};

use super::{
    center_by_label, kitchen_sink_shell, kitchen_sink_thread, mount_app, mount_app_with_server,
    render_twice, two_project_shell, type_into_composer,
};

#[gpui_kit::test]
fn discarding_a_draft_row_removes_it_and_undo_brings_it_back(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(two_project_shell(), cx);
            app.set_thread_for_test("thread-selected".to_owned(), kitchen_sink_thread(), cx);
        });
    });
    let _ = cx.update_window(window, |_, window, cx| {
        app.update(cx, |app, cx| {
            app.open_project_draft("proj-other".to_owned(), Some(window), cx);
        });
    });
    type_into_composer(cx, window, &app, "half a thought");
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_thread("thread-selected".to_owned(), cx)
        });
    });
    let row_label = "half a thought, Unsent draft, orbit";
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.render_frame(cx);
        assert!(window.try_find_by_label(row_label).is_some());
        assert!(window.try_find_by_label("Discard draft").is_some());
    });

    // The row's `x` discards the draft and offers `Undo`.
    let discard = match cx.update_window(window, |_, window, cx| {
        center_by_label(window, cx, "Discard draft")
    }) {
        Ok(pt) => pt,
        Err(err) => panic!("failed to locate the discard button: {err}"),
    };
    let _ = cx.update_window(window, |_, window, cx| {
        window.pointer_move(discard, None, cx);
        window.pointer_down(discard, MouseButton::Left, cx);
        window.pointer_up(discard, MouseButton::Left, cx);
        window.render_frame(cx);
        window.render_frame(cx);
        assert!(
            window.try_find_by_label(row_label).is_none(),
            "the row is gone"
        );
        assert!(window.try_find_by_label("Undo discard").is_some());
    });

    let undo = match cx.update_window(window, |_, window, cx| {
        center_by_label(window, cx, "Undo discard")
    }) {
        Ok(pt) => pt,
        Err(err) => panic!("failed to locate Undo: {err}"),
    };
    let _ = cx.update_window(window, |_, window, cx| {
        window.pointer_move(undo, None, cx);
        window.pointer_down(undo, MouseButton::Left, cx);
        window.pointer_up(undo, MouseButton::Left, cx);
        window.render_frame(cx);
        window.render_frame(cx);
        assert!(
            window.try_find_by_label(row_label).is_some(),
            "undo brings the draft row back with its text"
        );
        assert!(window.try_find_by_label("Undo discard").is_none());
    });
}

#[gpui_kit::test]
fn draft_row_menu_offers_copy_project_settings_and_discard(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(two_project_shell(), cx);
            app.set_thread_for_test("thread-selected".to_owned(), kitchen_sink_thread(), cx);
        });
    });
    let _ = cx.update_window(window, |_, window, cx| {
        app.update(cx, |app, cx| {
            app.open_project_draft("proj-other".to_owned(), Some(window), cx);
        });
    });
    type_into_composer(cx, window, &app, "menu draft");
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_thread("thread-selected".to_owned(), cx)
        });
    });
    let row = match cx.update_window(window, |_, window, cx| {
        center_by_label(window, cx, "menu draft, Unsent draft, orbit")
    }) {
        Ok(pt) => pt,
        Err(err) => panic!("failed to locate the draft row: {err}"),
    };
    let _ = cx.update_window(window, |_, window, cx| {
        window.pointer_move(row, None, cx);
        window.pointer_down(row, MouseButton::Right, cx);
        window.pointer_up(row, MouseButton::Right, cx);
        window.render_frame(cx);
        for label in ["Copy", "Project settings"] {
            assert!(
                window.try_find_by_label(label).is_some(),
                "{label} is listed"
            );
        }
        // The row's own `x` and the menu's destructive item.
        assert_eq!(window.find_all_by_label("Discard draft").len(), 2);
    });
    let copy = match cx.update_window(window, |_, window, cx| center_by_label(window, cx, "Copy")) {
        Ok(pt) => pt,
        Err(err) => panic!("failed to locate Copy: {err}"),
    };
    let _ = cx.update_window(window, |_, window, cx| {
        window.pointer_move(copy, None, cx);
        window.render_frame(cx);
    });
    let path = match cx.update_window(window, |_, window, cx| center_by_label(window, cx, "Path")) {
        Ok(pt) => pt,
        Err(err) => panic!("failed to locate Path: {err}"),
    };
    let _ = cx.update_window(window, |_, window, cx| {
        window.pointer_move(path, None, cx);
        window.pointer_down(path, MouseButton::Left, cx);
        window.pointer_up(path, MouseButton::Left, cx);
        window.render_frame(cx);
    });
    assert_eq!(
        cx.read(|cx| cx.read_from_clipboard().and_then(|item| item.text()))
            .as_deref(),
        Some("/tmp/orbit-parity"),
        "Copy > Path gives the draft's project folder"
    );
}

#[gpui_kit::test]
fn drafts_are_saved_to_disk_and_come_back_on_the_next_start(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    let dir =
        std::env::temp_dir().join(format!("conn-drafts-ui-{}", crate::drafts::new_draft_id()));
    let path = dir.join("drafts.json");
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_drafts_path_for_test(path.clone());
            app.set_shell(two_project_shell(), cx);
            app.set_thread_for_test("thread-selected".to_owned(), kitchen_sink_thread(), cx);
        });
    });
    let _ = cx.update_window(window, |_, window, cx| {
        app.update(cx, |app, cx| {
            app.open_project_draft("proj-other".to_owned(), Some(window), cx);
        });
    });
    type_into_composer(cx, window, &app, "survives a restart");
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_thread("thread-selected".to_owned(), cx);
        });
    });
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.render_frame(cx);
    });
    cx.update(|cx| app.update(cx, |app, cx| app.settle_drafts_for_test(cx)));
    let saved = std::fs::read_to_string(&path).expect("the drafts file is written");
    assert!(saved.contains("survives a restart"));

    // Discarding wipes the draft and its file entry; the saved copy is what a restart reads.
    let _ = cx.update_window(window, |_, window, cx| {
        let discard = center_by_label(window, cx, "Discard draft");
        window.pointer_move(discard, None, cx);
        window.pointer_down(discard, MouseButton::Left, cx);
        window.pointer_up(discard, MouseButton::Left, cx);
        window.render_frame(cx);
        window.render_frame(cx);
        assert!(
            window
                .try_find_by_label("survives a restart, Unsent draft, orbit")
                .is_none()
        );
    });
    std::fs::write(&path, saved).expect("puts the saved file back");
    cx.update(|cx| app.update(cx, |app, cx| app.restore_saved_drafts_for_test(cx)));
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.render_frame(cx);
        assert!(
            window
                .try_find_by_label("survives a restart, Unsent draft, orbit")
                .is_some(),
            "the saved draft is listed again, with its text"
        );
    });
    let _ = std::fs::remove_dir_all(dir);
}

#[gpui_kit::test]
fn picking_an_option_sets_the_typed_answer_aside_in_the_thread_draft(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_thread_for_test("thread-selected".to_owned(), kitchen_sink_thread(), cx);
        });
    });
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    let composer = cx.read(|cx| chat.read(cx).composer_for_test());
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        // Picking an option with nothing typed sets nothing aside.
        let vmpal = window.find_by_label("VMPal").bounds().center();
        window.pointer_move(vmpal, None, cx);
        window.pointer_down(vmpal, MouseButton::Left, cx);
        window.pointer_up(vmpal, MouseButton::Left, cx);
        window.render_frame(cx);
        assert_eq!(chat.read(cx).error_for_test(), None);

        chat.update(cx, |chat, cx| chat.focus_composer(window, cx));
        window.render_frame(cx);
        window.input("first try", cx);
        window.render_frame(cx);
        assert_eq!(composer.read(cx).draft_text_for_test(cx), "first try");
        let headless = window.find_by_label("Headless").bounds().center();
        window.pointer_move(headless, None, cx);
        window.pointer_down(headless, MouseButton::Left, cx);
        window.pointer_up(headless, MouseButton::Left, cx);
        window.render_frame(cx);

        let thread_draft = "thread:thread-selected";
        assert_eq!(composer.read(cx).draft_text_for_test(cx), "");
        assert_eq!(
            composer.read(cx).parked_text_for_test(thread_draft).as_deref(),
            Some("first try")
        );
        assert_eq!(
            chat.read(cx).error_for_test().as_deref(),
            Some(
                "Your typed text was set aside. It will be back in the composer once the question is answered."
            )
        );
        assert_eq!(window.find_by_label("Headless").selected(), Some(true));

        // A second answer goes after the first, with a blank line between.
        chat.update(cx, |chat, cx| chat.focus_composer(window, cx));
        window.render_frame(cx);
        window.input("second", cx);
        window.render_frame(cx);
        let vmpal = window.find_by_label("VMPal").bounds().center();
        window.pointer_move(vmpal, None, cx);
        window.pointer_down(vmpal, MouseButton::Left, cx);
        window.pointer_up(vmpal, MouseButton::Left, cx);
        window.render_frame(cx);
        assert_eq!(
            composer.read(cx).parked_text_for_test(thread_draft).as_deref(),
            Some("first try\n\nsecond")
        );
    });
}

#[gpui_kit::test]
fn draft_rows_open_and_menu_from_the_keyboard(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(two_project_shell(), cx);
            app.set_thread_for_test("thread-selected".to_owned(), kitchen_sink_thread(), cx);
        });
    });
    let _ = cx.update_window(window, |_, window, cx| {
        app.update(cx, |app, cx| {
            app.open_project_draft("proj-other".to_owned(), Some(window), cx);
        });
    });
    type_into_composer(cx, window, &app, "keyboard draft");
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_thread("thread-selected".to_owned(), cx);
        });
    });
    let label = "keyboard draft, Unsent draft, orbit";
    let row = match cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        center_by_label(window, cx, label)
    }) {
        Ok(pt) => pt,
        Err(err) => panic!("failed to locate the draft row: {err}"),
    };

    // A pressed row has the focus; the menu key opens its menu below the row.
    let _ = cx.update_window(window, |_, window, cx| {
        window.pointer_move(row, None, cx);
        window.pointer_down(row, MouseButton::Left, cx);
        window.key_down("shift-f10", false, cx);
        window.render_frame(cx);
    });
    assert!(
        cx.read(|cx| app.read(cx).thread_menu_open_for_test()),
        "Shift+F10 opens the focused draft row's menu"
    );
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.dismiss_shell_popovers_for_test(cx);
        });
    });

    // `Enter` reopens the draft.
    assert!(cx.read(|cx| app.read(cx).open_draft_for_test()).is_none());
    let _ = cx.update_window(window, |_, window, cx| {
        window.key_down("enter", false, cx);
        window.render_frame(cx);
    });
    assert_eq!(
        cx.read(|cx| app.read(cx).open_draft_for_test())
            .map(|d| d.1),
        Some("proj-other".to_owned()),
        "Enter on the focused draft row opens the draft"
    );
}

#[gpui_kit::test]
fn a_thread_with_unsent_input_shows_the_pen_and_discards_with_undo(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_thread_for_test(
                "thread-pinned".to_owned(),
                ThreadState::new("thread-pinned"),
                cx,
            );
        });
    });
    let pinned_mark = "Unsent draft";
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window.try_find_by_label(pinned_mark).is_none(),
            "no thread has unsent input yet"
        );
    });
    type_into_composer(cx, window, &app, "reply I have not sent");
    // The open thread's composer is on screen, so its row carries no mark.
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find_by_label(pinned_mark).is_none());
    });
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_thread_for_test(
                "thread-selected".to_owned(),
                ThreadState::new("thread-selected"),
                cx,
            );
        });
    });
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.render_frame(cx);
        assert!(
            window.try_find_by_label(pinned_mark).is_some(),
            "the thread left with unsent input gets the pen mark"
        );
    });

    // The row's `x` clears the input and offers `Undo`.
    let discard = match cx.update_window(window, |_, window, cx| {
        center_by_label(window, cx, "Discard draft")
    }) {
        Ok(pt) => pt,
        Err(err) => panic!("failed to locate the discard button: {err}"),
    };
    let _ = cx.update_window(window, |_, window, cx| {
        window.pointer_move(discard, None, cx);
        window.pointer_down(discard, MouseButton::Left, cx);
        window.pointer_up(discard, MouseButton::Left, cx);
        window.render_frame(cx);
        window.render_frame(cx);
        assert!(window.try_find_by_label(pinned_mark).is_none());
        assert!(window.try_find_by_label("Undo discard").is_some());
    });
    let undo = match cx.update_window(window, |_, window, cx| {
        center_by_label(window, cx, "Undo discard")
    }) {
        Ok(pt) => pt,
        Err(err) => panic!("failed to locate Undo: {err}"),
    };
    let _ = cx.update_window(window, |_, window, cx| {
        window.pointer_move(undo, None, cx);
        window.pointer_down(undo, MouseButton::Left, cx);
        window.pointer_up(undo, MouseButton::Left, cx);
        window.render_frame(cx);
        window.render_frame(cx);
        assert!(
            window.try_find_by_label(pinned_mark).is_some(),
            "undo brings the unsent input back"
        );
    });
}

/// The controls of a hovered row with unsent input stand apart: each takes the presses in its own
/// 24px, up to the edge it has beside the next one, and only it does.
#[gpui_kit::test]
fn the_controls_of_a_row_with_unsent_input_take_only_their_own_presses(cx: &mut TestAppContext) {
    use gpui_kit::{point, px, size};
    use std::time::Duration;

    cx.executor().allow_parking();
    let (http_base_url, tags, commands) = super::queue_tray::spawn_dispatch_server();
    let (window, app) = mount_app_with_server(
        cx,
        Some(crate::live::StartupServer {
            config: conn_client::ServerConfig {
                http_base_url,
                credential: conn_client::Credential::Bearer("test-token".to_owned()),
            },
            label: None,
            orbit_server_id: None,
        }),
    );
    super::wait_for_tag(&tags, "subscribeServerConfig");
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.toggle_settled_shelf(cx);
        });
    });

    // Whether `thread`'s own row has the pen mark.
    let unsent = |window: &gpui_kit::Window, thread: &str| {
        let mark = window
            .find_by_label(&format!("Thread mark: {thread}"))
            .bounds();
        window.find_all_by_label("Unsent draft").iter().any(|pen| {
            let at = pen.bounds().center().y;
            at > mark.top() && at < mark.bottom()
        })
    };

    for (thread, controls) in [
        (
            "thread-pinned",
            &["Discard draft", "Settle thread", "Unpin thread"][..],
        ),
        ("thread-failed", &["Discard draft", "Settle thread"]),
        ("thread-settled-1", &["Discard draft", "Un-settle thread"]),
    ] {
        for pressed in controls {
            for at_right_edge in [false, true] {
                // The reply is left in the thread; another one is open.
                for id in [thread, "thread-waiting"] {
                    cx.update(|cx| {
                        app.update(cx, |app, cx| {
                            app.set_thread_for_test(id.to_owned(), ThreadState::new(id), cx);
                        });
                    });
                    render_twice(cx, window);
                    if id == thread {
                        type_into_composer(cx, window, &app, "reply I have not sent");
                    }
                }
                let place = format!("{thread}, {pressed}, right edge: {at_right_edge}");
                cx.update_window(window, |_, window, cx| {
                    let row = window
                        .find_by_label(&format!("Thread mark: {thread}"))
                        .bounds();
                    window.pointer_move(row.center(), None, cx);
                    window.render_frame(cx);
                    assert!(unsent(window, thread), "{place}");
                    let targets: Vec<_> = controls
                        .iter()
                        .map(|label| {
                            let found: Vec<_> = window
                                .find_all_by_label(label)
                                .into_iter()
                                .map(|control| control.bounds())
                                .filter(|b| b.top() < row.bottom() && b.bottom() > row.top())
                                .collect();
                            assert_eq!(found.len(), 1, "{place}: one {label}");
                            assert_eq!(found[0].size, size(px(24.0), px(24.0)), "{place}");
                            found[0]
                        })
                        .collect();
                    for pair in targets.windows(2) {
                        assert_eq!(pair[1].left() - pair[0].right(), px(2.0), "{place}");
                    }
                    let new_thread = window.find("sidebar-new-thread").bounds();
                    let last = targets.last().expect("a control");
                    assert_eq!(last.center().x, new_thread.center().x, "{place}");

                    let at = controls
                        .iter()
                        .position(|label| label == pressed)
                        .expect("listed");
                    let target = targets[at];
                    let x = if at_right_edge {
                        target.right() - px(0.5)
                    } else {
                        target.left() + px(0.5)
                    };
                    let press = point(x, target.center().y);
                    window.pointer_move(press, None, cx);
                    window.pointer_down(press, MouseButton::Left, cx);
                    window.pointer_up(press, MouseButton::Left, cx);
                    window.render_frame(cx);
                    window.render_frame(cx);
                })
                .expect("the window is open");

                let expected = match *pressed {
                    "Settle thread" => Some("thread.settle"),
                    "Un-settle thread" => Some("thread.unsettle"),
                    "Unpin thread" => Some("thread.unpin"),
                    _ => None,
                };
                if let Some(expected) = expected {
                    let command = (0..250)
                        .find_map(|_| {
                            cx.run_until_parked();
                            commands.recv_timeout(Duration::from_millis(20)).ok()
                        })
                        .unwrap_or_else(|| panic!("{place}: no command"));
                    assert_eq!(command["type"], expected, "{place}");
                    assert_eq!(command["threadId"], thread, "{place}");
                }
                cx.run_until_parked();
                assert!(
                    commands.recv_timeout(Duration::from_millis(50)).is_err(),
                    "{place}: no other command"
                );
                render_twice(cx, window);
                cx.update_window(window, |_, window, _| {
                    assert_eq!(
                        unsent(window, thread),
                        expected.is_some(),
                        "{place}: only Discard clears the reply"
                    );
                })
                .expect("the window is open");
                assert_eq!(
                    super::open_thread(cx, &app).as_deref(),
                    Some("thread-waiting"),
                    "{place}: the row did not open"
                );
            }
        }
    }
}

#[gpui_kit::test]
fn a_threads_unsent_input_is_saved_and_comes_back_on_the_next_start(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    let dir =
        std::env::temp_dir().join(format!("conn-threads-ui-{}", crate::drafts::new_draft_id()));
    let path = dir.join("drafts.json");
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_drafts_path_for_test(path.clone());
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_thread_for_test(
                "thread-pinned".to_owned(),
                ThreadState::new("thread-pinned"),
                cx,
            );
        });
    });
    type_into_composer(cx, window, &app, "unsent across a restart");
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_thread_for_test(
                "thread-selected".to_owned(),
                ThreadState::new("thread-selected"),
                cx,
            );
        });
    });
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.render_frame(cx);
    });
    cx.update(|cx| app.update(cx, |app, cx| app.settle_drafts_for_test(cx)));
    let saved = std::fs::read_to_string(&path).expect("the drafts file is written");
    assert!(saved.contains("unsent across a restart"));

    let _ = cx.update_window(window, |_, window, cx| {
        let discard = center_by_label(window, cx, "Discard draft");
        window.pointer_move(discard, None, cx);
        window.pointer_down(discard, MouseButton::Left, cx);
        window.pointer_up(discard, MouseButton::Left, cx);
        window.render_frame(cx);
        window.render_frame(cx);
        assert!(window.try_find_by_label("Unsent draft").is_none());
    });
    std::fs::write(&path, saved).expect("puts the saved file back");
    cx.update(|cx| app.update(cx, |app, cx| app.restore_saved_drafts_for_test(cx)));
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.render_frame(cx);
        assert!(
            window.try_find_by_label("Unsent draft").is_some(),
            "the thread's unsent input is back"
        );
    });
    let _ = std::fs::remove_dir_all(dir);
}

/// The daily app runs; Conn is opened beside it (a `conn://` link, Finder), and then a draft is
/// typed in one thread and saved, and another in a second thread. Both must be on disk.
#[gpui_kit::test]
fn drafts_typed_beside_a_second_bundle_are_both_kept(cx: &mut TestAppContext) {
    use crate::handover::Started;
    use crate::state_owner::{Sibling, owner_among};

    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("drafts.json");
    // An app that starts: it reads the drafts file, then keeps its own drafts in memory.
    let start = |cx: &mut TestAppContext| {
        let (window, app) = mount_app(cx);
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.set_drafts_path_for_test(path.clone());
                app.restore_saved_drafts_for_test(cx);
                app.set_shell(kitchen_sink_shell(), cx);
            });
        });
        (window, app)
    };
    let open =
        |cx: &mut TestAppContext, app: &gpui_kit::Entity<crate::app::ConnMacApp>, id: &str| {
            cx.update(|cx| {
                app.update(cx, |app, cx| {
                    app.set_thread_for_test(id.to_owned(), ThreadState::new(id), cx);
                });
            });
        };

    let daily = start(cx);
    let running = Sibling {
        id: "dev.hardimpact.conn.dev",
        app: Started {
            pid: 10,
            start_time: 1,
        },
    };
    let conn = Started {
        pid: 11,
        start_time: 2,
    };
    let opened = match owner_among(&[running], Some(conn)) {
        // Conn ends before it reads any state and shows the daily app: the user goes on there.
        Some(owner) => {
            assert_eq!(owner, running);
            daily.clone()
        }
        None => start(cx),
    };

    for ((window, app), thread, text) in [
        (&daily, "thread-pinned", "typed first"),
        (&opened, "thread-selected", "typed second"),
    ] {
        open(cx, app, thread);
        type_into_composer(cx, *window, app, text);
        open(cx, app, "thread-other");
        let _ = cx.update_window(*window, |_, window, cx| {
            window.render_frame(cx);
            window.render_frame(cx);
        });
        cx.update(|cx| app.update(cx, |app, cx| app.settle_drafts_for_test(cx)));
    }
    let threads: Vec<_> = crate::drafts::load_saved_drafts(&path)
        .expect("the drafts file")
        .take_threads()
        .into_iter()
        .map(|(id, content)| (id, content.text))
        .collect();
    assert_eq!(
        threads,
        [
            ("thread-pinned".to_owned(), "typed first".to_owned()),
            ("thread-selected".to_owned(), "typed second".to_owned()),
        ]
    );
}

/// A note is typed under an approval, a queued message is edited, and the approval gives way to a
/// question. The drafts file then holds what a switch to another thread would leave: the note,
/// after the revision if one was typed, and never the queued text by itself. A restart brings it
/// back once, after the question.
#[gpui_kit::test]
fn a_note_under_a_queued_edit_survives_a_restart_as_a_question_follows_an_approval(
    cx: &mut TestAppContext,
) {
    for (typed, expected) in [
        ("", "a note under the approval"),
        (", revised", "fourth, revised\n\na note under the approval"),
    ] {
        a_note_survives_a_restart(cx, typed, expected);
    }
}

fn a_note_survives_a_restart(cx: &mut TestAppContext, typed: &str, expected: &str) {
    use super::request_order::{EDITED_RUN, pause_typing, queued_thread};
    use std::sync::atomic::{AtomicU64, Ordering};
    const THREAD: &str = "thread-selected";
    const NOTE: &str = "a note under the approval";
    static REVISIONS: AtomicU64 = AtomicU64::new(1_000);

    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("drafts.json");
    let start = |cx: &mut TestAppContext| {
        let (window, app) = mount_app(cx);
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.set_drafts_path_for_test(path.clone());
                app.restore_saved_drafts_for_test(cx);
                app.set_shell(kitchen_sink_shell(), cx);
            });
        });
        (window, app)
    };
    let show = |cx: &mut TestAppContext,
                (window, app): &(gpui_kit::AnyWindowHandle, gpui_kit::Entity<_>),
                id: &str,
                mut thread: ThreadState| {
        thread.thread_id = id.to_owned();
        thread.revision = REVISIONS.fetch_add(1, Ordering::Relaxed);
        cx.update(|cx| {
            app.update(cx, |app: &mut crate::app::ConnMacApp, cx| {
                app.set_thread_for_test(id.to_owned(), thread, cx);
            });
        });
        super::settle_timeline(cx, *window);
    };
    let flushed = |cx: &mut TestAppContext, app: &gpui_kit::Entity<crate::app::ConnMacApp>| {
        cx.update(|cx| app.update(cx, |app, cx| app.settle_drafts_for_test(cx)));
        crate::drafts::load_saved_drafts(&path)
            .expect("the drafts file")
            .take_threads()
            .into_iter()
            .map(|(id, content)| (id, content.text))
            .collect::<Vec<_>>()
    };
    let prompt = |cx: &mut TestAppContext, app: &gpui_kit::Entity<crate::app::ConnMacApp>| {
        cx.read(|cx| {
            let composer = app.read(cx).chat_for_test().read(cx).composer_for_test();
            composer.read(cx).draft_text_for_test(cx)
        })
    };

    let first = start(cx);
    let (window, app) = &first;
    show(cx, &first, THREAD, queued_thread(false, true));
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    cx.update_window(*window, |_, window, cx| {
        chat.update(cx, |chat, cx| chat.focus_composer(window, cx));
        window.render_frame(cx);
        window.input(NOTE, cx);
        window.render_frame(cx);
        chat.update(cx, |chat, cx| {
            chat.edit_queued_run_for_test(EDITED_RUN, window, cx);
        });
        window.press("cmd-down", cx);
        window.render_frame(cx);
        chat.update(cx, |chat, cx| {
            chat.accept_approval_for_test("approval-1", cx)
        });
        window.render_frame(cx);
    })
    .expect("mounted window");
    show(cx, &first, THREAD, queued_thread(true, false));
    pause_typing(cx, *window);
    assert_eq!(
        cx.read(|cx| chat.read(cx).request_stack_order_for_test()),
        ["question:input-1"],
        "the question has the top"
    );
    if !typed.is_empty() {
        cx.update_window(*window, |_, window, cx| window.input(typed, cx))
            .expect("mounted window");
        super::settle_timeline(cx, *window);
    }
    assert_eq!(prompt(cx, app), format!("fourth{typed}"), "still editing");
    let saved = [(THREAD.to_owned(), expected.to_owned())];
    assert_eq!(flushed(cx, app), saved);
    // The caret a session keeps is one in that draft: none in text the draft does not hold.
    let caret = cx.read(|cx| chat.read(cx).saved_composer_selection(cx));
    let kept = (!typed.is_empty()).then(|| {
        let end = "fourth, revised".len();
        (THREAD.to_owned(), end..end)
    });
    assert_eq!(caret, kept);

    // The restart: the question has its own prompt, and the thread's draft follows it.
    let second = start(cx);
    show(cx, &second, THREAD, queued_thread(true, false));
    assert_eq!(prompt(cx, &second.1), "", "the question's answer");
    assert_eq!(flushed(cx, &second.1), saved);
    show(cx, &second, THREAD, queued_thread(false, false));
    assert_eq!(prompt(cx, &second.1), expected);
    assert_eq!(flushed(cx, &second.1), saved);

    // In the app that goes on, a switch parks exactly what the file held.
    show(cx, &first, "thread-other", ThreadState::new("thread-other"));
    assert_eq!(prompt(cx, app), "");
    assert_eq!(flushed(cx, app), saved);
    show(cx, &first, THREAD, queued_thread(false, false));
    assert_eq!(prompt(cx, app), expected);
}

/// The thread's draft goes for good (its thread was deleted, or an update's outgoing app sent
/// it) while a queued message is edited over it: the edit ends with it, and none of its text is
/// left in the prompt or in the file.
#[gpui_kit::test]
fn a_dropped_thread_draft_takes_its_queued_edit_along(cx: &mut TestAppContext) {
    use super::request_order::{EDITED_RUN, queued_thread};
    const THREAD: &str = "thread-selected";
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_thread_for_test(THREAD.to_owned(), queued_thread(false, false), cx);
        });
    });
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    let composer = cx.read(|cx| chat.read(cx).composer_for_test());
    let drafts = |cx: &mut TestAppContext| {
        cx.read(|cx| {
            chat.read(cx)
                .saved_thread_drafts(cx)
                .into_iter()
                .map(|(id, content)| (id, content.text))
                .filter(|(_, text)| !text.is_empty())
                .collect::<Vec<_>>()
        })
    };
    let edit = |cx: &mut TestAppContext| {
        type_into_composer(cx, window, &app, "a note");
        cx.update_window(window, |_, window, cx| {
            chat.update(cx, |chat, cx| {
                chat.edit_queued_run_for_test(EDITED_RUN, window, cx);
            });
            window.press("cmd-down", cx);
            window.render_frame(cx);
            window.input(", revised", cx);
            window.render_frame(cx);
        })
        .expect("mounted window");
        assert_eq!(
            drafts(cx),
            [(THREAD.to_owned(), "fourth, revised\n\na note".to_owned())]
        );
    };
    let ended = |cx: &mut TestAppContext| {
        super::settle_timeline(cx, window);
        cx.read(|cx| {
            assert_eq!(chat.read(cx).editing_queued_run_id_for_test(), None);
            composer.read(cx).draft_text_for_test(cx)
        })
    };

    edit(cx);
    let undo = cx.update(|cx| chat.update(cx, |chat, cx| chat.discard_thread_draft(THREAD, cx)));
    assert_eq!(
        undo.map(|content| content.text).as_deref(),
        Some("fourth, revised\n\na note")
    );
    assert_eq!(ended(cx), "");
    assert!(drafts(cx).is_empty());

    // What an update's outgoing app saved last replaces the note and the edit over it.
    edit(cx);
    let saved = std::collections::HashMap::from([(
        crate::chat::thread_draft_key(THREAD),
        crate::drafts::DraftContent {
            text: "saved last".to_owned(),
            attachments: Vec::new(),
        },
    )]);
    cx.update_window(window, |_, window, cx| {
        chat.update(cx, |chat, cx| chat.replace_live_draft(&saved, window, cx));
    })
    .expect("mounted window");
    assert_eq!(ended(cx), "saved last");
    assert_eq!(drafts(cx), [(THREAD.to_owned(), "saved last".to_owned())]);
}
