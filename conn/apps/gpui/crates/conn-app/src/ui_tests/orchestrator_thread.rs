//! `startOrchestratorThread`: a panel starts a new General thread on the orchestrator Node,
//! there or nowhere, and never in a parked draft or the open composer.

use std::time::Duration;

use conn_client::{Credential, ServerConfig};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, MouseButton, TestAppContext};

use crate::app::ConnApp;

use super::{
    ScratchRefusal, click_row, mount_app_with_server, mount_with_agent_node, spawn_scratch_server,
    spawn_scratch_server_with, two_project_shell, wait_for_tag,
};

const PROMPT: &str = "Triage task 42 in the synthetic project";
const UNSENT: &str = "an unsent note";

/// Runs the app until `done` holds, or fails after about two seconds.
fn wait_until(
    cx: &mut TestAppContext,
    app: &Entity<ConnApp>,
    what: &str,
    done: impl Fn(&ConnApp, &gpui_kit::App) -> bool,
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

fn composer_text(cx: &mut TestAppContext, app: &Entity<ConnApp>) -> String {
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    let composer = cx.read(|cx| chat.read(cx).composer_for_test());
    cx.read(|cx| composer.read(cx).draft_text_for_test(cx))
}

/// The banner of a request that did not start: its error and the prompt it keeps.
fn unstarted(cx: &mut TestAppContext, app: &Entity<ConnApp>) -> Option<(String, String)> {
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    cx.read(|cx| chat.read(cx).unstarted_prompt_for_test())
}

/// Draws a frame: the composer shows the draft the app selected only once it renders.
fn render(cx: &mut TestAppContext, window: AnyWindowHandle) {
    cx.update_window(window, |_, window, cx| window.render_frame(cx))
        .expect("test window");
}

fn type_in_composer(cx: &mut TestAppContext, window: AnyWindowHandle, app: &Entity<ConnApp>) {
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

fn start(cx: &mut TestAppContext, window: AnyWindowHandle, app: &Entity<ConnApp>) {
    cx.update_window(window, |_, window, cx| {
        app.update(cx, |app, cx| {
            app.start_orchestrator_thread(PROMPT.to_owned(), Some(window), cx);
        });
    })
    .expect("test window");
}

/// Opens General on the agent Node, as New thread does, and returns its draft id.
async fn open_general(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    app: &Entity<ConnApp>,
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
) -> (AnyWindowHandle, Entity<ConnApp>, Requests) {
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

    // General falls back to the primary; the orchestrator action does not.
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
        Some((general, "nick-scratch".to_owned())),
        "the open draft stays"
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
        app.chat_for_test()
            .read(cx)
            .unstarted_prompt_for_test()
            .is_some()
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
