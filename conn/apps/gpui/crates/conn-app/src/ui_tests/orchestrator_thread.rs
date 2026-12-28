//! `startOrchestratorThread`: a panel starts a new General thread on the orchestrator Node,
//! there or nowhere, and never in a parked draft or the open composer.

use std::time::Duration;

use conn_client::{Credential, ServerConfig};
use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, MouseButton, TestAppContext};

use crate::app::ConnMacApp;
use crate::chat::UnstartedPrompt;

use super::queue_tray::{click, working_thread_with_queue};
use super::{
    ScratchRefusal, click_row, kitchen_sink_shell, kitchen_sink_thread, mount_app_with_server,
    mount_with_agent_node, settle_timeline, spawn_scratch_server, spawn_scratch_server_with,
    two_project_shell, wait_for_tag,
};

const PROMPT: &str = "Triage task 42 in the synthetic project";
const UNSENT: &str = "an unsent note";

/// Runs the app until `done` holds, or fails after about two seconds.
fn wait_until(
    cx: &mut TestAppContext,
    app: &Entity<ConnMacApp>,
    what: &str,
    done: impl Fn(&ConnMacApp, &gpui_kit::App) -> bool,
) {
    for _ in 0..200 {
        cx.run_until_parked();
        if cx.read(|cx| done(app.read(cx), cx)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for {what}");
}

fn composer_text(cx: &mut TestAppContext, app: &Entity<ConnMacApp>) -> String {
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    let composer = cx.read(|cx| chat.read(cx).composer_for_test());
    cx.read(|cx| composer.read(cx).draft_text_for_test(cx))
}

/// The banners of requests that did not start, oldest first.
fn unstarted_all(cx: &mut TestAppContext, app: &Entity<ConnMacApp>) -> Vec<UnstartedPrompt> {
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    cx.read(|cx| chat.read(cx).unstarted_prompts_for_test())
}

/// The latest banner of a request that did not start: its error and the prompt it keeps.
fn unstarted(cx: &mut TestAppContext, app: &Entity<ConnMacApp>) -> Option<(String, String)> {
    unstarted_all(cx, app)
        .pop()
        .map(|kept| (kept.error, kept.prompt))
}

/// Presses the Copy prompt of banner `id` and returns what it put on the clipboard.
fn copy_prompt(cx: &mut TestAppContext, window: AnyWindowHandle, id: u64) -> Option<String> {
    let element = format!("chat-unstarted-copy-prompt-{id}");
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.click(gpui_kit::SharedString::from(element), cx);
    })
    .expect("test window");
    cx.run_until_parked();
    cx.read(|cx| cx.read_from_clipboard().and_then(|item| item.text()))
}

/// Draws a frame: the composer shows the draft the app selected only once it renders.
fn render(cx: &mut TestAppContext, window: AnyWindowHandle) {
    cx.update_window(window, |_, window, cx| window.render_frame(cx))
        .expect("test window");
}

fn type_in_composer(cx: &mut TestAppContext, window: AnyWindowHandle, app: &Entity<ConnMacApp>) {
    render(cx, window);
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    cx.update_window(window, |_, window, cx| {
        chat.update(cx, |chat, cx| {
            chat.set_draft_text(UNSENT.into(), window, cx)
        });
    })
    .expect("test window");
    render(cx, window);
}

fn start(cx: &mut TestAppContext, window: AnyWindowHandle, app: &Entity<ConnMacApp>) {
    start_with(cx, window, app, PROMPT);
}

fn start_with(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    app: &Entity<ConnMacApp>,
    prompt: &str,
) {
    cx.update_window(window, |_, window, cx| {
        app.update(cx, |app, cx| {
            app.start_orchestrator_thread(prompt.to_owned(), Some(window), cx);
        });
    })
    .expect("test window");
}

/// Opens General on the agent Node, as New thread does, and returns its draft id.
async fn open_general(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    app: &Entity<ConnMacApp>,
) -> String {
    let start = cx
        .update_window(window, |_, window, cx| {
            app.update(cx, |app, cx| app.start_general_draft(Some(window), cx))
        })
        .expect("test window");
    let draft = start.await.expect("opened General draft");
    render(cx, window);
    draft
}

type Requests = (
    std::sync::mpsc::Receiver<String>,
    tokio::sync::mpsc::UnboundedReceiver<serde_json::Value>,
);

/// Mounts the app on `nick`, which is also the fleet's primary agent Node, with an empty shell.
fn mount_primary_orchestrator(
    cx: &mut TestAppContext,
) -> (AnyWindowHandle, Entity<ConnMacApp>, Requests) {
    use conn_desktop::orbit::{OrbitFleet, OrbitServerTarget, OrbitTargetKind, OrbitTargetStatus};

    let (primary_url, primary_tags, primary_launch) = spawn_scratch_server("nick-scratch");
    let fleet = OrbitFleet::from_targets(
        vec![OrbitServerTarget {
            server_id: "nick".to_owned(),
            label: "nick".to_owned(),
            url: primary_url.to_string(),
            server_version: None,
            registered_by: None,
            status: OrbitTargetStatus::Registered,
            cleanup_pending: false,
            kind: OrbitTargetKind::Node {
                node_name: "nick".to_owned(),
                roles: vec!["agent".to_owned()],
                is_primary_agent: true,
            },
        }],
        None,
    );
    let (window, app) = mount_app_with_server(
        cx,
        Some(crate::live::StartupServer {
            config: ServerConfig {
                http_base_url: primary_url,
                credential: Credential::Bearer("test-token".to_owned()),
            },
            label: Some("nick".to_owned()),
            orbit_server_id: Some("nick".to_owned()),
        }),
    );
    wait_for_tag(&primary_tags, "subscribeServerConfig");
    cx.update(|cx| app.update(cx, |app, _| app.set_fleet_for_test(fleet)));
    wait_until(cx, &app, "the primary connection", |app, _| {
        app.primary_connected_for_test()
    });
    (window, app, (primary_tags, primary_launch))
}

/// The agent Node is a linked environment: the thread launches there with exactly the prompt,
/// in a new draft, and is shown. The parked General draft and its unsent text are untouched.
#[gpui_kit::test]
async fn starts_a_new_general_thread_on_the_linked_orchestrator(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (primary_url, primary_tags, mut primary_launch) = spawn_scratch_server("nick-scratch");
    let (agent_url, agent_tags, mut agent_launch) = spawn_scratch_server("agent-scratch");
    let (window, app) = mount_with_agent_node(cx, primary_url, &primary_tags, agent_url);
    wait_for_tag(&agent_tags, "subscribeServerConfig");
    wait_until(cx, &app, "the agent Node", |app, _| {
        app.linked_connected_for_test("agent")
    });

    let general = open_general(cx, window, &app).await;
    type_in_composer(cx, window, &app);
    start(cx, window, &app);

    let launch = agent_launch.recv().await.expect("launch on the agent Node");
    assert_eq!(launch["projectId"], "agent-scratch");
    assert_eq!(launch["initialMessage"]["text"], PROMPT);
    assert_ne!(
        launch["sourceDraftId"], general,
        "a draft of its own, not the parked General draft"
    );
    wait_until(cx, &app, "the new thread", |app, _| {
        app.selected_thread_for_test() == Some("agent-scratch-thread")
    });
    assert!(primary_launch.try_recv().is_err(), "nothing on the primary");
    assert!(
        primary_tags
            .try_iter()
            .all(|tag| tag != "projects.ensureScratch"),
        "the primary connection makes no General project"
    );
    assert!(agent_launch.try_recv().is_err(), "exactly one launch");

    // New thread still opens the General draft the user left, with its text.
    assert_eq!(open_general(cx, window, &app).await, general);
    assert_eq!(composer_text(cx, &app), UNSENT);
}

/// The agent Node is the primary connection: the thread starts there.
#[gpui_kit::test]
async fn starts_on_the_primary_when_it_is_the_orchestrator(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (window, app, (_primary_tags, mut primary_launch)) = mount_primary_orchestrator(cx);
    cx.update(|cx| app.update(cx, |app, cx| app.set_shell(two_project_shell(), cx)));

    start(cx, window, &app);
    let launch = primary_launch.recv().await.expect("launch on the primary");
    assert_eq!(launch["projectId"], "nick-scratch");
    assert_eq!(launch["initialMessage"]["text"], PROMPT);
    wait_until(cx, &app, "the new thread", |app, _| {
        app.selected_thread_for_test() == Some("nick-scratch-thread")
    });
}

/// No model anywhere (no catalog, no project default, no thread): the launch is refused before
/// it leaves, the prompt lands in the new draft as it is drawn, and the draft the user typed in
/// keeps its note, also across renders.
#[gpui_kit::test]
async fn a_launch_without_a_model_keeps_the_prompt_in_the_new_draft_only(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (window, app, (_primary_tags, mut primary_launch)) = mount_primary_orchestrator(cx);
    let general = open_general(cx, window, &app).await;
    type_in_composer(cx, window, &app);
    assert_eq!(composer_text(cx, &app), UNSENT);

    start(cx, window, &app);
    wait_until(cx, &app, "the model error", |app, cx| {
        app.chat_for_test()
            .read(cx)
            .error_for_test()
            .is_some_and(|error| error.contains("Pick a model"))
    });
    render(cx, window);
    let (draft, project) = cx
        .read(|cx| app.read(cx).open_draft_for_test())
        .expect("the new draft is open");
    assert_ne!(draft, general, "a draft of its own");
    assert_eq!(project, "nick-scratch");
    assert_eq!(composer_text(cx, &app), PROMPT, "the prompt is recoverable");
    assert!(primary_launch.try_recv().is_err(), "nothing launched");

    assert_eq!(open_general(cx, window, &app).await, general);
    assert_eq!(composer_text(cx, &app), UNSENT, "the note is untouched");
}

/// An agent Node that is not connected (nothing listens on its port) takes nothing, and the
/// primary does not stand in for it: an error shows and the open draft keeps its text.
#[gpui_kit::test]
async fn an_unconnected_orchestrator_starts_nothing_anywhere(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (primary_url, primary_tags, mut primary_launch) = spawn_scratch_server("nick-scratch");
    let closed_port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .map(|addr| addr.port())
        .expect("free loopback port");
    let agent_url = url::Url::parse(&format!("http://127.0.0.1:{closed_port}")).expect("agent URL");
    let (window, app) = mount_with_agent_node(cx, primary_url, &primary_tags, agent_url);
    cx.run_until_parked();
    assert!(!cx.read(|cx| app.read(cx).linked_connected_for_test("agent")));

    // General waits on the agent Node too: neither falls back to the primary.
    let general = open_general(cx, window, &app).await;
    type_in_composer(cx, window, &app);
    while primary_tags.try_recv().is_ok() {}
    start(cx, window, &app);
    cx.run_until_parked();
    std::thread::sleep(Duration::from_millis(100));
    cx.run_until_parked();

    let (error, kept) = unstarted(cx, &app).expect("an error shows");
    assert!(error.contains("not connected"), "{error}");
    assert_eq!(kept, PROMPT, "the prompt is kept");
    assert!(
        primary_launch.try_recv().is_err(),
        "no launch on the primary"
    );
    assert!(
        primary_tags
            .try_iter()
            .all(|tag| tag != "projects.ensureScratch" && tag != "orchestration.launchThread"),
        "no request for a thread reaches the primary"
    );
    assert_eq!(
        cx.read(|cx| app.read(cx).open_draft_for_test()),
        Some((general, String::new())),
        "the open draft stays, on the agent Node that has not named its General project"
    );
    assert_eq!(composer_text(cx, &app), UNSENT);
}

/// No Node is the fleet's agent: an error shows and nothing reaches the primary.
#[gpui_kit::test]
async fn an_unknown_orchestrator_starts_nothing(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (primary_url, primary_tags, mut primary_launch) = spawn_scratch_server("nick-scratch");
    let (window, app) = mount_app_with_server(
        cx,
        Some(crate::live::StartupServer {
            config: ServerConfig {
                http_base_url: primary_url,
                credential: Credential::Bearer("test-token".to_owned()),
            },
            label: None,
            orbit_server_id: None,
        }),
    );
    wait_for_tag(&primary_tags, "subscribeServerConfig");
    cx.update(|cx| app.update(cx, |app, cx| app.set_shell(two_project_shell(), cx)));
    let before = cx.read(|cx| app.read(cx).open_draft_for_test());

    start(cx, window, &app);
    cx.run_until_parked();
    std::thread::sleep(Duration::from_millis(100));
    cx.run_until_parked();

    let (error, kept) = unstarted(cx, &app).expect("an error shows");
    assert!(error.contains("No orchestrator node"), "{error}");
    assert_eq!(kept, PROMPT, "the prompt is kept");
    assert!(primary_launch.try_recv().is_err(), "no launch");
    assert!(
        primary_tags
            .try_iter()
            .all(|tag| tag != "projects.ensureScratch" && tag != "orchestration.launchThread"),
        "no request for a thread"
    );
    assert_eq!(cx.read(|cx| app.read(cx).open_draft_for_test()), before);
}

/// The agent Node refuses the launch: the error shows and the prompt waits in the new draft,
/// while the parked General draft keeps its own text.
#[gpui_kit::test]
async fn a_failed_launch_shows_its_error_and_keeps_the_prompt(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (primary_url, primary_tags, _primary_launch) = spawn_scratch_server("nick-scratch");
    let (agent_url, agent_tags, mut agent_launch) =
        spawn_scratch_server_with("agent-scratch", ScratchRefusal::Launch);
    let (window, app) = mount_with_agent_node(cx, primary_url, &primary_tags, agent_url);
    wait_for_tag(&agent_tags, "subscribeServerConfig");
    wait_until(cx, &app, "the agent Node", |app, _| {
        app.linked_connected_for_test("agent")
    });
    let general = open_general(cx, window, &app).await;
    type_in_composer(cx, window, &app);

    start(cx, window, &app);
    let launch = agent_launch.recv().await.expect("launch on the agent Node");
    assert_eq!(launch["initialMessage"]["text"], PROMPT);
    wait_until(cx, &app, "the launch error", |app, cx| {
        app.chat_for_test()
            .read(cx)
            .error_for_test()
            .is_some_and(|error| error.contains("Could not create thread"))
    });
    render(cx, window);
    let (draft, project) = cx
        .read(|cx| app.read(cx).open_draft_for_test())
        .expect("the new draft stays open");
    assert_ne!(draft, general, "a draft of its own");
    assert_eq!(project, "agent-scratch");
    assert_eq!(composer_text(cx, &app), PROMPT, "the prompt is recoverable");
    assert_eq!(
        cx.read(|cx| app.read(cx).selected_thread_for_test().map(str::to_owned)),
        None
    );

    assert_eq!(open_general(cx, window, &app).await, general);
    assert_eq!(composer_text(cx, &app), UNSENT);
}

/// The agent Node cannot make its General project (a dropped connection): nothing launches,
/// the open draft keeps its text, and the exact prompt stays in a banner that a reconnect's
/// cleared error does not take away, ready for Copy prompt.
#[gpui_kit::test]
async fn a_refused_general_project_keeps_the_prompt_and_launches_nothing(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (primary_url, primary_tags, mut primary_launch) = spawn_scratch_server("nick-scratch");
    let (agent_url, agent_tags, mut agent_launch) =
        spawn_scratch_server_with("agent-scratch", ScratchRefusal::Scratch);
    let (window, app) = mount_with_agent_node(cx, primary_url, &primary_tags, agent_url);
    wait_for_tag(&agent_tags, "subscribeServerConfig");
    wait_until(cx, &app, "the agent Node", |app, _| {
        app.linked_connected_for_test("agent")
    });
    let open = cx
        .update_window(window, |_, window, cx| {
            app.update(cx, |app, cx| {
                app.open_project_draft("proj-other".to_owned(), Some(window), cx)
            })
        })
        .expect("test window");
    type_in_composer(cx, window, &app);

    start(cx, window, &app);
    wait_until(cx, &app, "the refusal", |app, cx| {
        !app.chat_for_test()
            .read(cx)
            .unstarted_prompts_for_test()
            .is_empty()
    });
    let (error, kept) = unstarted(cx, &app).expect("an error shows");
    assert!(
        error.contains("Could not start the orchestrator thread"),
        "{error}"
    );
    assert_eq!(kept, PROMPT, "the exact prompt is kept");
    assert!(
        agent_launch.try_recv().is_err(),
        "no launch on the agent Node"
    );
    assert!(
        primary_launch.try_recv().is_err(),
        "no launch on the primary"
    );
    assert!(
        primary_tags
            .try_iter()
            .all(|tag| tag != "projects.ensureScratch" && tag != "orchestration.launchThread"),
        "nothing falls back to the primary"
    );
    assert_eq!(
        cx.read(|cx| app.read(cx).open_draft_for_test()),
        Some((open, "proj-other".to_owned())),
        "the open draft stays"
    );
    assert_eq!(composer_text(cx, &app), UNSENT, "the composer is untouched");

    // A cleared error (as a reconnect clears it) leaves the prompt; Copy prompt gives it back.
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    cx.update(|cx| chat.update(cx, |chat, cx| chat.set_error(None, cx)));
    assert_eq!(
        unstarted(cx, &app).map(|(_, prompt)| prompt).as_deref(),
        Some(PROMPT)
    );
    render(cx, window);
    click_row(cx, window, "Copy prompt", MouseButton::Left);
    assert_eq!(
        cx.read(|cx| cx.read_from_clipboard().and_then(|item| item.text()))
            .as_deref(),
        Some(PROMPT)
    );
}

/// Two requests refused during one outage (no General project on the agent Node, then no
/// orchestrator at all) each keep their exact prompt in a banner of their own; neither touches
/// the open composer or launches anywhere. The same prompt refused again keeps one banner.
#[gpui_kit::test]
async fn refusals_during_one_outage_each_keep_their_prompt(cx: &mut TestAppContext) {
    use conn_desktop::orbit::OrbitFleet;

    const SECOND: &str = "Triage task 43 in the synthetic project";
    cx.executor().allow_parking();
    let (primary_url, primary_tags, mut primary_launch) = spawn_scratch_server("nick-scratch");
    let (agent_url, agent_tags, mut agent_launch) =
        spawn_scratch_server_with("agent-scratch", ScratchRefusal::Scratch);
    let (window, app) = mount_with_agent_node(cx, primary_url, &primary_tags, agent_url);
    wait_for_tag(&agent_tags, "subscribeServerConfig");
    wait_until(cx, &app, "the agent Node", |app, _| {
        app.linked_connected_for_test("agent")
    });
    cx.update_window(window, |_, window, cx| {
        app.update(cx, |app, cx| {
            app.open_project_draft("proj-other".to_owned(), Some(window), cx)
        })
    })
    .expect("test window");
    type_in_composer(cx, window, &app);

    start(cx, window, &app);
    wait_until(cx, &app, "the first refusal", |app, cx| {
        app.chat_for_test()
            .read(cx)
            .unstarted_prompts_for_test()
            .len()
            == 1
    });
    cx.update(|cx| {
        app.update(cx, |app, _| {
            app.set_fleet_for_test(OrbitFleet::from_targets(Vec::new(), None))
        })
    });
    start_with(cx, window, &app, SECOND);
    cx.run_until_parked();
    let kept = unstarted_all(cx, &app);
    assert_eq!(
        kept.iter().map(|k| k.prompt.as_str()).collect::<Vec<_>>(),
        [PROMPT, SECOND],
        "each refused prompt has its own banner"
    );
    assert!(
        kept[0]
            .error
            .contains("Could not start the orchestrator thread")
    );
    assert!(kept[1].error.contains("No orchestrator node"));

    assert_eq!(copy_prompt(cx, window, kept[0].id).as_deref(), Some(PROMPT));
    assert_eq!(copy_prompt(cx, window, kept[1].id).as_deref(), Some(SECOND));

    start_with(cx, window, &app, SECOND);
    cx.run_until_parked();
    assert_eq!(
        unstarted_all(cx, &app).len(),
        2,
        "the same prompt keeps one banner"
    );

    render(cx, window);
    assert_eq!(composer_text(cx, &app), UNSENT, "the composer is untouched");
    assert!(
        agent_launch.try_recv().is_err(),
        "no launch on the agent Node"
    );
    assert!(
        primary_launch.try_recv().is_err(),
        "no launch on the primary"
    );
    assert!(
        primary_tags
            .try_iter()
            .all(|tag| tag != "projects.ensureScratch" && tag != "orchestration.launchThread"),
        "nothing falls back to the primary"
    );
}

/// With the web panel filling the window there is no chat column: a refusal gives it back, so
/// the error and Copy prompt are on screen, and nothing launches.
#[gpui_kit::test]
async fn a_refusal_under_a_maximized_panel_shows_in_the_window(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (primary_url, primary_tags, mut primary_launch) = spawn_scratch_server("nick-scratch");
    let (window, app) = mount_app_with_server(
        cx,
        Some(crate::live::StartupServer {
            config: ServerConfig {
                http_base_url: primary_url,
                credential: Credential::Bearer("test-token".to_owned()),
            },
            label: None,
            orbit_server_id: None,
        }),
    );
    wait_for_tag(&primary_tags, "subscribeServerConfig");
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_thread_for_test("thread-selected".to_owned(), kitchen_sink_thread(), cx);
            app.toggle_right_panel(cx);
            app.toggle_right_panel_maximized(cx);
        })
    });
    render(cx, window);
    assert!(
        cx.read(|cx| app.read(cx).right_panel_state_for_test().0),
        "maximized"
    );
    cx.update_window(window, |_, window, _| {
        assert!(
            window.try_find("chat-composer-attach").is_none(),
            "no chat column"
        );
    })
    .expect("test window");

    start(cx, window, &app);
    cx.run_until_parked();
    render(cx, window);
    cx.update_window(window, |_, window, cx| {
        assert!(
            window.try_find("chat-composer-attach").is_some(),
            "the chat is back"
        );
        assert!(
            window.try_find_by_label("Copy prompt").is_some(),
            "the refusal and its prompt are on screen"
        );
        let _ = cx;
    })
    .expect("test window");
    let (error, kept) = unstarted(cx, &app).expect("an error shows");
    assert!(error.contains("No orchestrator node"), "{error}");
    assert_eq!(kept, PROMPT);
    assert!(
        !cx.read(|cx| app.read(cx).right_panel_state_for_test().0),
        "no longer maximized"
    );
    assert!(primary_launch.try_recv().is_err(), "no launch");
    assert!(
        primary_tags
            .try_iter()
            .all(|tag| tag != "projects.ensureScratch" && tag != "orchestration.launchThread"),
        "no request for a thread"
    );
}

/// The user is editing a queued message over an unsent note when the panel starts a thread:
/// the thread starts with exactly the prompt, and the original thread comes back with its note
/// and its queue as they were.
#[gpui_kit::test]
async fn a_queued_edit_keeps_the_note_it_stood_in_for(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (window, app, (_primary_tags, mut primary_launch)) = mount_primary_orchestrator(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_thread_for_test(
                "thread-selected".to_owned(),
                working_thread_with_queue(&["first in line"]),
                cx,
            );
        })
    });
    settle_timeline(cx, window);
    type_in_composer(cx, window, &app);
    click(cx, window, "chat-queue-more-0-q-1");
    click(cx, window, "chat-queue-menu-0");
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    assert_eq!(
        cx.read(|cx| chat.read(cx).editing_queued_run_id_for_test()),
        Some("run-q-1".to_owned()),
        "editing the queued message"
    );
    assert_eq!(composer_text(cx, &app), "first in line");

    start(cx, window, &app);
    let launch = primary_launch.recv().await.expect("launch on the primary");
    assert_eq!(launch["initialMessage"]["text"], PROMPT);
    wait_until(cx, &app, "the new thread", |app, _| {
        app.selected_thread_for_test() == Some("nick-scratch-thread")
    });
    render(cx, window);

    cx.update(|cx| app.update(cx, |app, cx| app.select_thread("thread-selected", cx)));
    settle_timeline(cx, window);
    assert_eq!(composer_text(cx, &app), UNSENT, "the note is back");
    assert_eq!(
        cx.read(|cx| chat.read(cx).queue_tray_run_ids_for_test()),
        vec!["run-q-1".to_owned()],
        "the queue is unchanged"
    );
    assert_eq!(
        cx.read(|cx| chat.read(cx).editing_queued_run_id_for_test()),
        None
    );
}

/// As [`a_queued_edit_keeps_the_note_it_stood_in_for`], with a revision typed in the edit: the
/// thread starts with exactly the prompt, the edit is not sent, and the original thread keeps
/// both the revision and the note, with its queue unchanged.
#[gpui_kit::test]
async fn an_unsaved_queued_edit_survives_a_panel_launch(cx: &mut TestAppContext) {
    const REVISION: &str = "first in line, revised";
    cx.executor().allow_parking();
    let (window, app, (primary_tags, mut primary_launch)) = mount_primary_orchestrator(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_thread_for_test(
                "thread-selected".to_owned(),
                working_thread_with_queue(&["first in line"]),
                cx,
            );
        })
    });
    settle_timeline(cx, window);
    type_in_composer(cx, window, &app);
    click(cx, window, "chat-queue-more-0-q-1");
    click(cx, window, "chat-queue-menu-0");
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    cx.update_window(window, |_, window, cx| {
        chat.update(cx, |chat, cx| {
            chat.set_draft_text(REVISION.to_owned(), window, cx)
        });
    })
    .expect("test window");
    while primary_tags.try_recv().is_ok() {}

    start(cx, window, &app);
    let launch = primary_launch.recv().await.expect("launch on the primary");
    assert_eq!(launch["initialMessage"]["text"], PROMPT);
    wait_until(cx, &app, "the new thread", |app, _| {
        app.selected_thread_for_test() == Some("nick-scratch-thread")
    });
    render(cx, window);

    cx.update(|cx| app.update(cx, |app, cx| app.select_thread("thread-selected", cx)));
    settle_timeline(cx, window);
    assert_eq!(
        composer_text(cx, &app),
        format!("{REVISION}\n\n{UNSENT}"),
        "the revision and the note are both kept"
    );
    assert_eq!(
        cx.read(|cx| chat.read(cx).queue_tray_run_ids_for_test()),
        vec!["run-q-1".to_owned()],
        "the queue is unchanged"
    );
    assert_eq!(
        cx.read(|cx| chat.read(cx).editing_queued_run_id_for_test()),
        None
    );
    assert!(
        primary_tags
            .try_iter()
            .all(|tag| tag != "orchestration.dispatchCommand"),
        "the edit is not sent"
    );
}
