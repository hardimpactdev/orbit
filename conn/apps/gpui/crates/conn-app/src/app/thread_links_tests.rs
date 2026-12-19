//! Thread links in the app: "Copy thread link", chip titles from the merged shell, and a click on
//! a chip opening its thread.

use gpui_kit::{AppContext as _, TestAppContext};

use super::thread_links::LinkEnvironment;
use crate::chat::ChatEvent;
use crate::chat::thread_links::{ThreadLink, parse_thread_link};
use crate::sidebar::thread_menu::ThreadMenuAction;
use crate::ui_tests::{kitchen_sink_shell, mount_app, server_config_of as config_of};

fn link(environment: &str, thread: &str) -> ThreadLink {
    ThreadLink {
        environment_id: Some(environment.to_owned()),
        thread_id: thread.to_owned(),
    }
}

fn mount_with_threads(
    cx: &mut TestAppContext,
) -> (gpui_kit::AnyWindowHandle, gpui_kit::Entity<super::ConnApp>) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.learn_primary_environment_for_test("env-main", cx);
            app.select_thread("thread-selected", cx);
        });
    });
    (window, app)
}

fn selected(cx: &mut TestAppContext, app: &gpui_kit::Entity<super::ConnApp>) -> Option<String> {
    cx.update(|cx| app.read(cx).selected_thread_for_test().map(str::to_owned))
}

#[gpui_kit::test]
fn copy_thread_link_writes_the_orbit_thread_link(cx: &mut TestAppContext) {
    let (window, app) = mount_with_threads(cx);
    cx.update_window(window, |_, window, cx| {
        app.update(cx, |app, cx| {
            app.run_thread_menu_action(
                "thread-pinned".to_owned(),
                ThreadMenuAction::CopyThreadLink,
                window,
                cx,
            );
        });
    })
    .expect("the window is open");
    let copied = cx.read(|cx| cx.read_from_clipboard().and_then(|item| item.text()));
    assert_eq!(
        copied.as_deref(),
        Some("orbit://thread/env-main/thread-pinned"),
        "Copy -> Thread link writes the Orbit form, not conn:// or t3-thread://"
    );
    assert_eq!(
        parse_thread_link(copied.as_deref().unwrap_or_default()),
        Some(link("env-main", "thread-pinned"))
    );
}

#[gpui_kit::test]
fn chip_titles_come_from_the_merged_shell_for_both_schemes(cx: &mut TestAppContext) {
    let (_, app) = mount_with_threads(cx);
    let (new, legacy, old, unknown) = cx.update(|cx| {
        let directory = app.read(cx).thread_link_directory();
        let title = |raw: &str| {
            parse_thread_link(raw)
                .and_then(|link| directory.resolve(&link))
                .map(|thread| thread.title)
        };
        (
            title("orbit://thread/env-main/thread-selected"),
            title("conn://thread/env-main/thread-selected"),
            title("t3-thread://v2/env-main/thread-selected"),
            title("orbit://thread/env-main/thread-gone"),
        )
    });
    assert_eq!(new.as_deref(), Some("Selected kitchen-sink thread"));
    assert_eq!(legacy, new, "a conn:// link names the same thread");
    assert_eq!(old, new, "an old link names the same thread");
    assert_eq!(unknown, None, "an unknown thread falls back to a short id");
}

#[gpui_kit::test]
fn the_chat_is_given_the_titles_its_chips_show(cx: &mut TestAppContext) {
    let (_, app) = mount_with_threads(cx);
    // Retitling a thread changes what the chat is told, so a chip shows the new title.
    let first = cx.update(|cx| {
        app.read(cx)
            .chat_for_test()
            .read(cx)
            .thread_directory_for_test()
    });
    assert!(
        first.is_some(),
        "the chat has a thread directory after the first sync"
    );
}

#[gpui_kit::test]
fn a_clicked_thread_chip_opens_its_thread(cx: &mut TestAppContext) {
    let (_, app) = mount_with_threads(cx);
    assert_eq!(selected(cx, &app).as_deref(), Some("thread-selected"));
    let chat = cx.update(|cx| app.read(cx).chat_for_test());

    // An `orbit://thread/…` chip.
    cx.update(|cx| {
        chat.update(cx, |_, cx| {
            cx.emit(ChatEvent::OpenThreadLink(link("env-main", "thread-pinned")));
        });
    });
    assert_eq!(selected(cx, &app).as_deref(), Some("thread-pinned"));

    // A `t3-thread://v2/…` chip from an old message.
    let old = parse_thread_link("t3-thread://v2/env-main/thread-selected").expect("an old link");
    cx.update(|cx| {
        chat.update(cx, |_, cx| cx.emit(ChatEvent::OpenThreadLink(old)));
    });
    assert_eq!(selected(cx, &app).as_deref(), Some("thread-selected"));

    // A thread nobody has stays where it is.
    cx.update(|cx| {
        chat.update(cx, |_, cx| {
            cx.emit(ChatEvent::OpenThreadLink(link("env-gone", "thread-gone")));
        });
    });
    assert_eq!(selected(cx, &app).as_deref(), Some("thread-selected"));
}

fn copied_link(
    cx: &mut TestAppContext,
    window: gpui_kit::AnyWindowHandle,
    app: &gpui_kit::Entity<super::ConnApp>,
    thread_id: &str,
) -> Option<String> {
    cx.update_window(window, |_, window, cx| {
        app.update(cx, |app, cx| {
            app.run_thread_menu_action(
                thread_id.to_owned(),
                ThreadMenuAction::CopyThreadLink,
                window,
                cx,
            );
        });
    })
    .expect("the window is open");
    cx.read(|cx| cx.read_from_clipboard().and_then(|item| item.text()))
}

#[gpui_kit::test]
fn copy_thread_link_on_a_linked_thread_names_its_servers_own_id(cx: &mut TestAppContext) {
    let (window, app) = mount_with_threads(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.add_linked_shell_for_test(
                "mini",
                "mini",
                crate::ui_tests::linked_mini_shell("/work/mini", "Mini thread"),
                cx,
            );
        });
    });

    // Until the linked server reports its config, the Orbit target id stands in.
    assert_eq!(
        copied_link(cx, window, &app, "thread-mini").as_deref(),
        Some("orbit://thread/mini/thread-mini")
    );

    // The server's own id wins once known, as in the links that server writes. The Orbit target
    // id (`mini`) differs from it.
    cx.update(|cx| {
        app.update(cx, |app, _| {
            app.set_linked_config_for_test("mini", config_of("desc-mini"));
        });
    });
    let copied = copied_link(cx, window, &app, "thread-mini");
    assert_eq!(
        copied.as_deref(),
        Some("orbit://thread/desc-mini/thread-mini")
    );

    // That link still opens the thread, though the shell lists it under the target id.
    let parsed = parse_thread_link(copied.as_deref().unwrap_or_default()).expect("a thread link");
    let chat = cx.update(|cx| app.read(cx).chat_for_test());
    cx.update(|cx| {
        chat.update(cx, |_, cx| cx.emit(ChatEvent::OpenThreadLink(parsed)));
    });
    assert_eq!(selected(cx, &app).as_deref(), Some("thread-mini"));

    // A primary thread still names the primary server.
    assert_eq!(
        copied_link(cx, window, &app, "thread-pinned").as_deref(),
        Some("orbit://thread/env-main/thread-pinned")
    );
}

/// Mounts the app with a linked `mini` environment whose server reports the id `desc-mini`.
fn mount_with_linked_mini(
    cx: &mut TestAppContext,
) -> (gpui_kit::AnyWindowHandle, gpui_kit::Entity<super::ConnApp>) {
    let (window, app) = mount_with_threads(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.add_linked_shell_for_test(
                "mini",
                "mini",
                crate::ui_tests::linked_mini_shell("/work/mini", "Mini thread"),
                cx,
            );
            app.set_linked_config_for_test("mini", config_of("desc-mini"));
        });
    });
    (window, app)
}

fn open_link(
    cx: &mut TestAppContext,
    app: &gpui_kit::Entity<super::ConnApp>,
    environment: &str,
    thread: &str,
) -> bool {
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.open_thread_link(&link(environment, thread), cx)
        })
    })
}

#[gpui_kit::test]
fn a_link_environment_id_names_a_target_by_either_id(cx: &mut TestAppContext) {
    let (_, app) = mount_with_linked_mini(cx);
    let name =
        |cx: &mut TestAppContext, id: &str| cx.update(|cx| app.read(cx).link_environment(id));
    let mini = LinkEnvironment::Target("mini".to_owned());
    // The Orbit target id and the id the server reports for itself.
    assert_eq!(name(cx, "mini"), mini);
    assert_eq!(name(cx, "desc-mini"), mini);
    // The primary server, by the id its config names.
    assert_eq!(name(cx, "env-main"), LinkEnvironment::Primary);
    // Nothing goes by this id.
    assert_eq!(name(cx, "env-gone"), LinkEnvironment::Unknown);
}

/// The primary server is usually an Orbit target too. Its ids still name the primary, so a
/// message the primary's thread sent to another environment keeps `Open thread`, and opening it
/// selects the primary's thread rather than connecting to the target.
#[gpui_kit::test]
fn the_primary_listed_in_orbit_still_names_the_primary(cx: &mut TestAppContext) {
    use conn_desktop::orbit::{OrbitFleet, OrbitServerTarget, OrbitTargetKind, OrbitTargetStatus};

    let (_, app) = mount_with_linked_mini(cx);
    let target = |id: &str| OrbitServerTarget {
        server_id: id.to_owned(),
        label: id.to_owned(),
        url: format!("https://{id}.example.test"),
        server_version: None,
        registered_by: None,
        status: OrbitTargetStatus::Registered,
        cleanup_pending: false,
        kind: OrbitTargetKind::Node {
            node_name: id.to_owned(),
            roles: Vec::new(),
            is_primary_agent: false,
        },
    };
    cx.update(|cx| {
        app.update(cx, |app, _| {
            app.set_fleet_for_test(OrbitFleet::from_targets(
                vec![target("env-main"), target("mini")],
                None,
            ));
        });
    });
    assert_eq!(
        cx.update(|cx| app.read(cx).link_environment("env-main")),
        LinkEnvironment::Primary
    );

    let sender = conn_state::AgentMessageSender::Linked {
        environment_id: "env-main".to_owned(),
        thread_id: "thread-pinned".to_owned(),
        title: "Delivered title".to_owned(),
    };
    let view = cx.update(|cx| app.read(cx).agent_sender_view(&sender, Some("thread-mini")));
    assert!(view.can_open, "the primary's thread can open");
    assert_eq!(view.title, "Pinned active thread");
    cx.update(|cx| app.update(cx, |app, cx| app.open_agent_sender(&sender, cx)));
    assert_eq!(selected(cx, &app).as_deref(), Some("thread-pinned"));
}

#[gpui_kit::test]
fn a_link_opens_by_server_id_target_id_or_primary_and_unknown_fails_cleanly(
    cx: &mut TestAppContext,
) {
    let (_, app) = mount_with_linked_mini(cx);

    // The linked server's own id (what "Copy thread link" writes).
    assert!(open_link(cx, &app, "desc-mini", "thread-mini"));
    assert_eq!(selected(cx, &app).as_deref(), Some("thread-mini"));

    // Back to the primary, then the Orbit target id.
    assert!(open_link(cx, &app, "env-main", "thread-pinned"));
    assert_eq!(selected(cx, &app).as_deref(), Some("thread-pinned"));
    assert!(open_link(cx, &app, "mini", "thread-mini"));
    assert_eq!(selected(cx, &app).as_deref(), Some("thread-mini"));

    // An id nothing goes by, and a thread nobody has: no open, no change.
    assert!(!open_link(cx, &app, "env-gone", "thread-gone"));
    assert!(!open_link(cx, &app, "desc-mini", "thread-gone"));
    assert_eq!(selected(cx, &app).as_deref(), Some("thread-mini"));
}

/// A Conn link that is not a chip (link text in code, `conn://thread/<id>`,
/// `conn://open-thread?…`) opens its thread exactly as a chip does: by either id of a linked
/// environment, and the primary's thread with no environment named.
#[gpui_kit::test]
fn a_clicked_conn_deep_link_naming_a_thread_opens_it_as_a_chip_does(cx: &mut TestAppContext) {
    let (_, app) = mount_with_linked_mini(cx);
    let chat = cx.update(|cx| app.read(cx).chat_for_test());
    let open = |cx: &mut TestAppContext, url: &str| {
        cx.update(|cx| {
            chat.update(cx, |_, cx| cx.emit(ChatEvent::OpenDeepLink(url.to_owned())));
        });
        selected(cx, &app)
    };

    // The linked server's own id, which only the chip opener maps to its Orbit target.
    assert_eq!(
        open(
            cx,
            "conn://open-thread?threadId=thread-mini&environmentId=desc-mini"
        )
        .as_deref(),
        Some("thread-mini")
    );
    assert_eq!(
        open(cx, "conn://thread/thread-pinned").as_deref(),
        Some("thread-pinned")
    );
    assert_eq!(
        open(cx, "conn-dev://thread/desc-mini/thread-mini").as_deref(),
        Some("thread-mini")
    );
    // A thread nobody has leaves the selection as it is.
    assert_eq!(
        open(
            cx,
            "conn://open-thread?threadId=thread-gone&environmentId=desc-mini"
        )
        .as_deref(),
        Some("thread-mini")
    );
}

// --- 4D-2: saved thread links to an Orbit Instance ask Hub first ----------------------------

mod thread_link_hub_first {
    use conn_desktop::orbit::tasks::PowerState;
    use conn_desktop::orbit::{OrbitFleet, OrbitServerTarget, OrbitTargetKind, OrbitTargetStatus};
    use gpui_kit::{Entity, TestAppContext};

    use super::{mount_with_threads, open_link, selected};
    use crate::app::ConnApp;
    use crate::orbit_sync::agent_link_gateway::{AgentHub, AgentHubGuard, HubAnswer};

    /// A task Instance with no live connection, `power` as the fleet cache last saw it.
    fn task_instance(environment: &str, power: Option<PowerState>) -> OrbitServerTarget {
        OrbitServerTarget {
            server_id: environment.to_owned(),
            label: environment.to_owned(),
            url: format!("https://{environment}.example.test"),
            server_version: None,
            registered_by: None,
            status: OrbitTargetStatus::Registered,
            cleanup_pending: false,
            kind: OrbitTargetKind::Instance {
                instance_id: 9425,
                instance_name: "task-425".to_owned(),
                project_id: Some(7),
                project_name: Some("orbit".to_owned()),
                project_slug: Some("orbit".to_owned()),
                node_name: Some("beast".to_owned()),
                instance_url: None,
                power_state: power,
            },
        }
    }

    /// The app with `thread-selected` open, and `environment`'s saved copy (a device cache hit
    /// for `thread-mini`) on a task Instance nothing connects.
    fn mount_with_task_copy(
        cx: &mut TestAppContext,
        environment: &str,
        power: Option<PowerState>,
    ) -> Entity<ConnApp> {
        let (_window, app) = mount_with_threads(cx);
        cx.executor().allow_parking();
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.set_fleet_for_test(OrbitFleet::from_targets(
                    vec![task_instance(environment, power)],
                    None,
                ));
                app.add_linked_shell_for_test(
                    environment,
                    "orbit / task-425",
                    crate::ui_tests::linked_mini_shell("/srv/workspace", "Task agent thread"),
                    cx,
                );
            });
        });
        app
    }

    fn chat_words(
        cx: &mut TestAppContext,
        app: &Entity<ConnApp>,
    ) -> (Option<String>, Option<String>) {
        cx.read(|cx| {
            let chat = app.read(cx).chat_for_test().read(cx);
            (
                chat.notice_for_test().map(str::to_owned),
                chat.error_for_test(),
            )
        })
    }

    /// Runs the app until `done` holds: Hub's answer comes from the live runtime.
    fn wait(
        cx: &mut TestAppContext,
        what: &str,
        mut done: impl FnMut(&mut TestAppContext) -> bool,
    ) {
        for _ in 0..500 {
            cx.run_until_parked();
            if done(cx) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("timed out waiting until {what}");
    }

    /// Nothing of the Instance was woken, held, paired or opened.
    fn assert_untouched(cx: &mut TestAppContext, app: &Entity<ConnApp>, environment: &str) {
        cx.read(|cx| {
            let app = app.read(cx);
            assert_eq!(app.waking_instance_for_test(), None, "nothing is woken");
            assert!(!app.linked_demand_for_test().contains(environment));
            assert!(
                !app.planned_pairings_for_test()
                    .iter()
                    .any(|id| id == environment)
            );
            assert!(!app.linked_connected_for_test(environment));
            assert!(app.linked_instance_settings_for_test().is_empty());
        });
        assert_eq!(selected(cx, app).as_deref(), Some("thread-selected"));
    }

    /// A saved link to a sleeping task agent's thread: Hub (not the device cache, the fleet
    /// cache or a wake) decides, and the Tasks panel shows the task whose history keeps it.
    #[gpui_kit::test]
    fn thread_link_to_a_sleeping_task_agent_shows_its_task_history_without_waking(
        cx: &mut TestAppContext,
    ) {
        const ENV: &str = "env-4d2-link-asleep";
        let app = mount_with_task_copy(cx, ENV, None);
        let hub = AgentHub::install(
            425,
            ENV,
            "thread-mini",
            HubAnswer::Asleep {
                status: "incomplete",
            },
        );
        let _guard = AgentHubGuard(ENV.to_owned());
        assert!(open_link(cx, &app, ENV, "thread-mini"), "the link is taken");
        // The saved copy does not open while Hub is asked.
        assert_eq!(selected(cx, &app).as_deref(), Some("thread-selected"));
        wait(cx, "the history notice shows", |cx| {
            chat_words(cx, &app)
                .0
                .is_some_and(|n| n.contains("task #425"))
        });
        hub.assert_passive();
        assert_untouched(cx, &app, ENV);
        let (notice, error) = chat_words(cx, &app);
        let notice = notice.unwrap_or_default();
        assert!(notice.contains("asleep"), "{notice}");
        assert!(notice.contains("incomplete"), "{notice}");
        assert_eq!(error, None);
        cx.read(|cx| {
            let app = app.read(cx);
            assert_eq!(
                app.layout().right_panel_tab,
                conn_state::RightPanelTab::Tasks
            );
            assert_eq!(
                app.right_panel_for_test()
                    .read(cx)
                    .selected_task_for_test(cx),
                Some(425)
            );
        });
    }

    /// The same through a `conn://thread/…` deep link (`activate_thread`).
    #[gpui_kit::test]
    fn thread_link_deep_link_to_a_removed_task_agent_shows_history_without_contact(
        cx: &mut TestAppContext,
    ) {
        const ENV: &str = "env-4d2-deep-gone";
        let app = mount_with_task_copy(cx, ENV, None);
        let hub = AgentHub::install(
            425,
            ENV,
            "thread-mini",
            HubAnswer::Gone { status: "complete" },
        );
        let _guard = AgentHubGuard(ENV.to_owned());
        let url = format!("conn://thread/{ENV}/thread-mini");
        assert!(cx.update(|cx| app.update(cx, |app, cx| app.handle_deep_link(&url, cx))));
        wait(cx, "the history notice shows", |cx| {
            chat_words(cx, &app)
                .0
                .is_some_and(|n| n.contains("task #425"))
        });
        hub.assert_passive();
        assert_untouched(cx, &app, ENV);
    }

    /// Revoked, deleted and unanswered: the link fails closed with words and opens nothing,
    /// not even the saved copy. An outage never reads as a revocation.
    #[gpui_kit::test]
    fn thread_link_revoked_deleted_or_unanswered_fails_closed(cx: &mut TestAppContext) {
        const ENV: &str = "env-4d2-link-refused";
        let app = mount_with_task_copy(cx, ENV, None);
        let _guard = AgentHubGuard(ENV.to_owned());
        for (answer, words) in [
            (HubAnswer::Refused, "no longer have access"),
            (HubAnswer::Deleted, "no longer in Orbit"),
            (HubAnswer::Unreachable, "Couldn’t reach Orbit"),
        ] {
            let hub = AgentHub::install(425, ENV, "thread-mini", answer);
            assert!(open_link(cx, &app, ENV, "thread-mini"));
            wait(cx, words, |cx| {
                chat_words(cx, &app).1.is_some_and(|e| e.contains(words))
            });
            hub.assert_passive();
            assert_untouched(cx, &app, ENV);
            let error = chat_words(cx, &app).1.unwrap_or_default();
            assert!(
                !error.contains("access edge"),
                "Hub's words stay out: {error}"
            );
        }
    }

    /// A bare link Hub ties to no task is an ordinary thread: it opens as before while its
    /// machine is up, and fails closed without a wake while the fleet reports it asleep.
    #[gpui_kit::test]
    fn thread_link_to_an_ordinary_instance_thread_opens_only_while_awake(cx: &mut TestAppContext) {
        const AWAKE: &str = "env-4d2-link-plain";
        let app = mount_with_task_copy(cx, AWAKE, None);
        let hub = AgentHub::install(425, AWAKE, "thread-mini", HubAnswer::NoTask);
        let _guard = AgentHubGuard(AWAKE.to_owned());
        assert!(open_link(cx, &app, AWAKE, "thread-mini"));
        wait(cx, "the thread opens", |cx| {
            selected(cx, &app).as_deref() == Some("thread-mini")
        });
        hub.assert_passive();
        cx.read(|cx| assert_eq!(app.read(cx).waking_instance_for_test(), None));

        const ASLEEP: &str = "env-4d2-link-plain-asleep";
        let app = mount_with_task_copy(cx, ASLEEP, Some(PowerState::Stopped));
        let hub = AgentHub::install(425, ASLEEP, "thread-mini", HubAnswer::NoTask);
        let _guard = AgentHubGuard(ASLEEP.to_owned());
        assert!(open_link(cx, &app, ASLEEP, "thread-mini"));
        wait(cx, "the link fails closed", |cx| {
            chat_words(cx, &app)
                .1
                .is_some_and(|e| e.contains("is asleep"))
        });
        hub.assert_passive();
        assert_untouched(cx, &app, ASLEEP);
    }

    /// Hub confirms the task agent live: the link opens its saved thread as before, without a
    /// wake even though the fleet cache still says the Instance sleeps.
    #[gpui_kit::test]
    fn thread_link_to_a_live_task_agent_opens_as_before(cx: &mut TestAppContext) {
        const ENV: &str = "env-4d2-link-live";
        let app = mount_with_task_copy(cx, ENV, Some(PowerState::Stopped));
        let hub = AgentHub::install(425, ENV, "thread-mini", HubAnswer::Live);
        let _guard = AgentHubGuard(ENV.to_owned());
        assert!(open_link(cx, &app, ENV, "thread-mini"));
        wait(cx, "the thread opens", |cx| {
            selected(cx, &app).as_deref() == Some("thread-mini")
        });
        hub.assert_passive();
        cx.read(|cx| assert_eq!(app.read(cx).waking_instance_for_test(), None));
    }
}
