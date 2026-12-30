//! Files shows on every thread and lists the folder the agent runs in, on the thread's own
//! server: a No project thread on another machine (`agent`'s `/home/orbit`) included. A folder
//! is a path on one server, so no server is ever asked for another server's path.

use std::sync::Arc;
use std::time::Duration;

use conn_client::{Credential, ServerConfig};
use conn_state::{PanelSurface, RightPanelTab};
use futures::{SinkExt as _, StreamExt as _};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

use super::{
    kitchen_sink_shell, linked_mini_shell, mount_app, mount_app_with_server, panel_request,
    render_frames,
};
use crate::app::ConnMacApp;

type Requests = std::sync::mpsc::Receiver<(String, Value)>;

/// What every file holds.
const FILE_TEXT: &str = "# Agents\nsecond\nthird\n";

/// The folder `agent` runs its No project threads in (`--scratch-dir`).
const AGENT_HOME: &str = "/home/orbit";
const THREAD_TITLE: &str = "Orchestrator-Only Work Routing";
/// What each server's folders hold, so the tree's rows say which server listed them.
const PRIMARY_FILES: &[&str] = &["README.md"];
const AGENT_FILES: &[&str] = &["AGENTS.md", "CLAUDE.md"];

/// A loopback server whose every folder holds `files`. It reports each `projects.*` file
/// request and leaves every other request unanswered.
fn spawn_files_server(files: &'static [&'static str]) -> (url::Url, Requests) {
    spawn_files_server_with(files, None)
}

/// [`spawn_files_server`], which answers a file read only once `reads` lets it.
fn spawn_files_server_with(
    files: &'static [&'static str],
    reads: Option<Arc<tokio::sync::Semaphore>>,
) -> (url::Url, Requests) {
    let (tx, rx) = std::sync::mpsc::channel();
    let addr = crate::live::RT.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a loopback listener");
        let addr = listener.local_addr().expect("a listener address");
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let tx = tx.clone();
                let reads = reads.clone();
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                        return;
                    };
                    while let Some(Ok(Message::Text(text))) = ws.next().await {
                        for frame in conn_ws::decode_client_message(&text).unwrap_or_default() {
                            let conn_ws::FromClient::Request(req) = frame else {
                                continue;
                            };
                            let answer = match req.tag.as_str() {
                                "projects.listEntries" => json!({
                                    "entries": files
                                        .iter()
                                        .map(|path| json!({"path": path, "kind": "file"}))
                                        .collect::<Vec<_>>(),
                                    "truncated": false,
                                }),
                                // A path is a file when its name is one of `files`, in any folder.
                                "filesystem.getMetadata" => json!({
                                    "entries": req.payload["paths"]
                                        .as_array()
                                        .map(Vec::as_slice)
                                        .unwrap_or_default()
                                        .iter()
                                        .map(|path| {
                                            let name = path
                                                .as_str()
                                                .and_then(|p| p.rsplit('/').next())
                                                .unwrap_or_default();
                                            if files.contains(&name) {
                                                json!({"kind": "file", "byteLength": 9})
                                            } else {
                                                Value::Null
                                            }
                                        })
                                        .collect::<Vec<_>>(),
                                }),
                                "projects.searchEntries" => json!({
                                    "entries": [],
                                    "truncated": false,
                                }),
                                "projects.readFile" => json!({
                                    "relativePath": req.payload["relativePath"],
                                    "contents": FILE_TEXT,
                                    "byteLength": FILE_TEXT.len(),
                                    "truncated": false,
                                }),
                                _ => continue,
                            };
                            let _ = tx.send((req.tag.clone(), req.payload.clone()));
                            if req.tag == "projects.readFile"
                                && let Some(reads) = &reads
                                && let Ok(permit) = reads.acquire().await
                            {
                                permit.forget();
                            }
                            let reply = conn_ws::FromServer::Exit {
                                request_id: req.id,
                                exit: conn_ws::Exit::success(answer),
                            };
                            let _ = ws
                                .send(Message::Text(conn_ws::encode_server_frame(&reply).into()))
                                .await;
                        }
                    }
                });
            }
        });
        addr
    });
    (
        url::Url::parse(&format!("http://{addr}")).expect("a loopback URL"),
        rx,
    )
}

fn config(url: url::Url) -> ServerConfig {
    ServerConfig {
        http_base_url: url,
        credential: Credential::Bearer("test-token".to_owned()),
    }
}

/// The Files tree: its folder, its rows and the line it shows while it has nothing to list.
fn tree(
    cx: &mut TestAppContext,
    app: &Entity<ConnMacApp>,
) -> (Option<String>, Vec<String>, Option<&'static str>) {
    cx.read(|cx| {
        let files = app
            .read(cx)
            .right_panel_for_test()
            .read(cx)
            .files_for_test();
        let (root, rows, status) = files.read(cx).tree_for_test();
        (root.map(str::to_owned), rows, status)
    })
}

/// Runs the app until the tree lists `rows`.
fn wait_for_rows(cx: &mut TestAppContext, app: &Entity<ConnMacApp>, rows: &[&str]) {
    for _ in 0..300 {
        cx.run_until_parked();
        if tree(cx, app).1 == rows {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("the tree never listed {rows:?}: {:?}", tree(cx, app));
}

/// Runs the app until `done` holds. A server's reply reaches the app after the server records
/// the request, so a state the reply sets is polled for, not read once.
fn wait_until(
    cx: &mut TestAppContext,
    what: &str,
    mut done: impl FnMut(&mut TestAppContext) -> bool,
) {
    for _ in 0..300 {
        cx.run_until_parked();
        if done(cx) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("{what} never happened");
}

/// The right panel's active surface.
fn active_surface(cx: &mut TestAppContext, app: &Entity<ConnMacApp>) -> Option<PanelSurface> {
    cx.read(|cx| app.read(cx).right_panel_tabs().active().cloned())
}

/// Runs the app a while longer, so a request that should not be sent would have arrived.
fn settle(cx: &mut TestAppContext) {
    for _ in 0..25 {
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(10));
    }
    cx.run_until_parked();
}

/// Every file request `requests` heard since the last call.
fn heard(requests: &Requests) -> Vec<(String, Value)> {
    std::iter::from_fn(|| requests.try_recv().ok()).collect()
}

/// The folder of every `projects.listEntries` that `requests` heard since the last call.
fn listed(requests: &Requests) -> Vec<String> {
    heard(requests)
        .into_iter()
        .filter(|(tag, _)| tag == "projects.listEntries")
        .map(|(_, payload)| payload["cwd"].as_str().unwrap_or_default().to_owned())
        .collect()
}

/// The id the merged thread list gives the linked thread.
fn linked_thread(cx: &mut TestAppContext, app: &Entity<ConnMacApp>) -> String {
    cx.read(|cx| {
        app.read(cx)
            .shell()
            .threads
            .iter()
            .find(|t| t.title == THREAD_TITLE)
            .map(|t| t.id.clone())
            .expect("the linked thread is listed")
    })
}

/// Lists `agent`'s No project thread, which runs in `folder` (no Git repository).
fn list_agents_thread(cx: &mut TestAppContext, app: &Entity<ConnMacApp>, folder: &str) -> String {
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.add_linked_shell_for_test(
                "agent",
                "agent",
                linked_mini_shell(folder, THREAD_TITLE),
                cx,
            );
            app.set_linked_scratch_root_for_test("agent", folder);
        })
    });
    linked_thread(cx, app)
}

/// Lists `agent`'s No project thread in `/home/orbit` and shows it.
fn show_agents_no_project_thread(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    app: &Entity<ConnMacApp>,
) -> String {
    let thread = list_agents_thread(cx, app, AGENT_HOME);
    cx.update(|cx| app.update(cx, |app, cx| app.select_thread(&thread, cx)));
    render_frames(cx, window);
    thread
}

/// Mounts the app on this Mac's server (`nick`), with `agent` linked.
fn mount_with_agent(
    cx: &mut TestAppContext,
) -> (AnyWindowHandle, Entity<ConnMacApp>, Requests, Requests) {
    let (primary_url, primary_requests) = spawn_files_server(PRIMARY_FILES);
    let (agent_url, agent_requests) = spawn_files_server(AGENT_FILES);
    let (window, app) = mount_app_with_server(
        cx,
        Some(crate::live::StartupServer {
            config: config(primary_url),
            label: Some("nick".to_owned()),
            orbit_server_id: Some("nick".to_owned()),
        }),
    );
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.connect_linked_for_test("agent", config(agent_url), cx);
        })
    });
    (window, app, primary_requests, agent_requests)
}

/// Nick's report: a `No project` thread on `agent`, sitting in `/home/orbit`. `Open a surface`
/// lists Files, and Files lists that folder on `agent` itself, so `AGENTS.md` opens. The
/// primary server (this Mac) is never asked for another machine's folder.
#[gpui_kit::test]
fn a_no_project_thread_on_another_server_browses_the_agents_folder_there(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (window, app, primary_requests, agent_requests) = mount_with_agent(cx);
    let thread = show_agents_no_project_thread(cx, window, &app);
    assert_eq!(
        cx.read(|cx| app.read(cx).thread_environment_for_test(&thread)),
        Some("agent".to_owned())
    );
    cx.read(|cx| {
        let (offered, _) = app.read(cx).offered_and_visible_tabs_for_test();
        assert!(
            offered.contains(&RightPanelTab::Files),
            "a No project thread on another server offers Files"
        );
    });

    // `Open a surface` lists Files; its row opens the tree.
    cx.update(|cx| app.update(cx, |app, cx| app.toggle_right_panel(cx)));
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.click("right-panel-launcher-files", cx);
        window.render_frame(cx);
    });
    cx.read(|cx| {
        assert_eq!(
            app.read(cx).right_panel_tabs().active(),
            Some(&PanelSurface::Kind(RightPanelTab::Files))
        );
    });
    wait_for_rows(cx, &app, AGENT_FILES);
    settle(cx);
    let (root, _, status) = tree(cx, &app);
    assert_eq!(root.as_deref(), Some(AGENT_HOME));
    assert_eq!(status, None);
    assert_eq!(
        listed(&agent_requests),
        [AGENT_HOME],
        "agent lists its own folder, once"
    );

    // `AGENTS.md` opens from the tree, read on `agent`.
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.click("tree-row-AGENTS.md", cx);
        window.render_frame(cx);
    });
    let mut read = Vec::new();
    for _ in 0..300 {
        cx.run_until_parked();
        read.extend(heard(&agent_requests));
        if read.iter().any(|(tag, _)| tag == "projects.readFile") {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        read.iter().any(|(tag, payload)| tag == "projects.readFile"
            && payload["cwd"] == AGENT_HOME
            && payload["relativePath"] == "AGENTS.md"),
        "agent reads the file: {read:?}"
    );
    let opened = Some(PanelSurface::File("AGENTS.md".to_owned()));
    wait_until(cx, "AGENTS.md opening", |cx| {
        active_surface(cx, &app) == opened
    });
    assert_eq!(active_surface(cx, &app), opened);
    let primary = heard(&primary_requests);
    assert!(
        primary
            .iter()
            .all(|(_, payload)| payload["cwd"] != AGENT_HOME),
        "this Mac's server is never asked for agent's folder: {primary:?}"
    );
}

/// Shows a thread on this Mac's server, then `agent`'s thread, then the first again. Each
/// switch lists the shown thread's folder once, on its own server, and neither server hears
/// the other's path. `agent_folder` is `agent`'s folder; `None` gives it the very path the
/// local thread has, which the new server must still list itself.
fn switch_between_servers(cx: &mut TestAppContext, agent_folder: Option<&str>) {
    cx.executor().allow_parking();
    let (window, app, primary_requests, agent_requests) = mount_with_agent(cx);

    cx.update(|cx| app.update(cx, |app, cx| app.select_thread("thread-selected", cx)));
    render_frames(cx, window);
    wait_for_rows(cx, &app, PRIMARY_FILES);
    settle(cx);
    let local_folder = tree(cx, &app).0.expect("the local thread has a folder");
    assert_ne!(local_folder, AGENT_HOME);
    assert_eq!(listed(&primary_requests), [local_folder.as_str()]);
    assert!(listed(&agent_requests).is_empty());

    let agent_folder = agent_folder.unwrap_or(&local_folder).to_owned();
    let agent_thread = list_agents_thread(cx, &app, &agent_folder);
    settle(cx);
    assert!(
        listed(&primary_requests).is_empty() && listed(&agent_requests).is_empty(),
        "listing another server's threads lists no folder"
    );

    for round in 0..2 {
        // To `agent`: its server lists its folder, once. This Mac's server hears nothing.
        cx.update(|cx| app.update(cx, |app, cx| app.select_thread(&agent_thread, cx)));
        render_frames(cx, window);
        wait_for_rows(cx, &app, AGENT_FILES);
        settle(cx);
        assert_eq!(tree(cx, &app).0.as_deref(), Some(agent_folder.as_str()));
        assert_eq!(
            listed(&agent_requests),
            [agent_folder.as_str()],
            "round {round}: agent lists its folder once"
        );
        assert!(
            listed(&primary_requests).is_empty(),
            "round {round}: this Mac's server is not asked while agent's thread shows"
        );

        // Back to this Mac: its server lists the local folder, once. `agent` hears nothing.
        cx.update(|cx| app.update(cx, |app, cx| app.select_thread("thread-selected", cx)));
        render_frames(cx, window);
        wait_for_rows(cx, &app, PRIMARY_FILES);
        settle(cx);
        assert_eq!(tree(cx, &app).0.as_deref(), Some(local_folder.as_str()));
        assert_eq!(
            listed(&primary_requests),
            [local_folder.as_str()],
            "round {round}: this Mac's server lists its folder once"
        );
        assert!(
            listed(&agent_requests).is_empty(),
            "round {round}: agent is not asked while the local thread shows"
        );
    }
}

/// Local thread, then `agent`'s `/home/orbit`, then back: one listing per switch, each on the
/// right server. Before, the connection changed ahead of the folder, so `agent` was asked for
/// this Mac's path and this Mac for `/home/orbit`.
#[gpui_kit::test]
fn switching_servers_never_asks_one_for_the_others_folder(cx: &mut TestAppContext) {
    switch_between_servers(cx, Some(AGENT_HOME));
}

/// Two servers can hold the same path (a checkout at the same place on both machines). The
/// folder does not change on the switch, but its server does, so the tree lists it again on
/// the new server. Before, the tree was cleared and stayed empty.
#[gpui_kit::test]
fn switching_servers_with_the_same_folder_path_lists_it_on_the_new_server(cx: &mut TestAppContext) {
    switch_between_servers(cx, None);
}

/// A thread on another server shows before that server is connected. Files says it is
/// connecting, then lists the folder once the connection is there, through the connection's
/// own events: nobody selects the thread again. Before, the tree stayed empty.
#[gpui_kit::test]
fn files_lists_the_folder_once_the_threads_server_connects(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (agent_url, agent_requests) = spawn_files_server(AGENT_FILES);
    let (window, app) = mount_app(cx);
    cx.update(|cx| app.update(cx, |app, cx| app.set_shell(kitchen_sink_shell(), cx)));
    show_agents_no_project_thread(cx, window, &app);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_right_panel_tab(RightPanelTab::Files, cx)
        })
    });
    render_frames(cx, window);
    let (root, rows, status) = tree(cx, &app);
    assert_eq!(root.as_deref(), Some(AGENT_HOME), "the folder is known");
    assert!(rows.is_empty());
    assert!(
        status.is_some_and(|line| line.starts_with("Connecting")),
        "{status:?}"
    );
    assert!(heard(&agent_requests).is_empty());

    // Only the connection starts. Its status events reach the app and sync the panel.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.connect_linked_for_test("agent", config(agent_url), cx);
        })
    });
    wait_for_rows(cx, &app, AGENT_FILES);
    settle(cx);
    assert!(cx.read(|cx| app.read(cx).linked_connected_for_test("agent")));
    assert_eq!(tree(cx, &app).2, None);
    assert_eq!(
        listed(&agent_requests),
        [AGENT_HOME],
        "the folder is listed once, when the connection arrives"
    );
}

/// An agent's `files_reveal` on a connected No project thread succeeds end to end: Files
/// opens the file on the thread's server, finds the lines and answers `ok`.
#[gpui_kit::test]
fn an_agents_files_reveal_succeeds_on_a_connected_no_project_thread(cx: &mut TestAppContext) {
    use conn_contract::source::{FilesAction, SourceLines};
    cx.executor().allow_parking();
    let (window, app, primary_requests, agent_requests) = mount_with_agent(cx);
    let thread = show_agents_no_project_thread(cx, window, &app);
    wait_for_rows(cx, &app, AGENT_FILES);

    let request = panel_request(json!({
        "requestId": "req-reveal",
        "threadId": thread,
        "panel": "files",
        "focusWindow": false,
    }));
    let mut answer = cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.dispatch_files_action_for_test(
                request,
                Some(FilesAction::Reveal {
                    path: "AGENTS.md".to_owned(),
                    lines: SourceLines {
                        start_line: 1,
                        end_line: 1,
                    },
                    excerpt: "# Agents".to_owned(),
                }),
                Some("agent"),
                cx,
            )
        })
    });
    let mut response = None;
    for _ in 0..300 {
        render_frames(cx, window);
        if let Ok(reply) = answer.try_recv() {
            response = Some(reply);
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let response = response.expect("the reveal is answered");
    assert!(response.panel.ok, "{:?}", response.panel.error);
    assert_eq!(response.panel.error, None);
    cx.read(|cx| {
        assert_eq!(
            app.read(cx).right_panel_tabs().active(),
            Some(&PanelSurface::File("AGENTS.md".to_owned()))
        );
    });
    let read = heard(&agent_requests);
    assert!(
        read.iter().any(|(tag, payload)| tag == "projects.readFile"
            && payload["cwd"] == AGENT_HOME
            && payload["relativePath"] == "AGENTS.md"),
        "agent reads the file: {read:?}"
    );
    let primary = heard(&primary_requests);
    assert!(
        primary
            .iter()
            .all(|(_, payload)| payload["cwd"] != AGENT_HOME),
        "this Mac's server is never asked for agent's folder: {primary:?}"
    );
}

// ------------------------------------------------ threads bound to a folder (2G-7)

/// The folder `thread-selected` is bound to on this Mac. Its project and the scratch folder
/// hold files of the same names.
const BOUND: &str = "/Users/nick/bound-notes";
const SCRATCH: &str = "/Users/nick/.conn/scratch";

/// Binds `thread-selected` to `folder` exactly as stored (`Some("")` included) and shows it.
fn show_bound_local_thread(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    app: &Entity<ConnMacApp>,
    folder: Option<&str>,
) {
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            let mut shell = kitchen_sink_shell();
            for thread in &mut shell.threads {
                if thread.id == "thread-selected" {
                    thread.folder_path = folder.map(str::to_owned);
                }
            }
            app.set_shell(shell, cx);
            app.set_scratch_root_for_test(SCRATCH);
            app.select_thread("thread-selected", cx);
            app.select_right_panel_tab(RightPanelTab::Files, cx);
        })
    });
    render_frames(cx, window);
}

/// Clicks a chat link to `path` (written relative when it does not start with `/`).
fn click_chat_link(cx: &mut TestAppContext, app: &Entity<ConnMacApp>, path: &str) {
    let link = crate::chat::markdown::FileLink {
        location: conn_contract::source::SourceLocation {
            path: path.to_owned(),
            lines: None,
        },
        relative: !path.starts_with('/'),
    };
    cx.update(|cx| app.update(cx, |app, cx| app.open_chat_file(link, cx)));
}

/// Runs the app until `requests` heard a `tag` request, returning all it heard.
fn wait_for_tag(cx: &mut TestAppContext, requests: &Requests, tag: &str) -> Vec<(String, Value)> {
    let mut seen = Vec::new();
    for _ in 0..300 {
        cx.run_until_parked();
        seen.extend(heard(requests));
        if seen.iter().any(|(t, _)| t == tag) {
            settle(cx);
            seen.extend(heard(requests));
            return seen;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("no {tag} request: {seen:?}");
}

fn chat_error(cx: &mut TestAppContext, app: &Entity<ConnMacApp>) -> Option<String> {
    cx.read(|cx| app.read(cx).chat_for_test().read(cx).error_for_test())
}

/// `README.md` is in the bound folder, the project and the scratch folder alike. Files lists the
/// bound folder, a chat link checks and opens only the bound folder's file (no project root, no
/// search by name), a missing file says so, a folder link opens the tree, and a reopened thread
/// still reads its folder.
#[gpui_kit::test]
fn a_bound_thread_browses_and_links_into_its_folder_alone(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (window, app, primary_requests, _agent_requests) = mount_with_agent(cx);
    show_bound_local_thread(cx, window, &app, Some(BOUND));
    wait_for_rows(cx, &app, PRIMARY_FILES);
    settle(cx);
    assert_eq!(tree(cx, &app).0.as_deref(), Some(BOUND));
    assert_eq!(listed(&primary_requests), [BOUND]);
    assert_eq!(
        cx.read(|cx| app
            .read(cx)
            .chat_for_test()
            .read(cx)
            .workspace_root()
            .map(str::to_owned)),
        Some(BOUND.to_owned()),
        "chat links resolve against the bound folder"
    );

    // A duplicate name: only the bound folder's file is checked and read.
    click_chat_link(cx, &app, "README.md");
    let seen = wait_for_tag(cx, &primary_requests, "projects.readFile");
    let checked: Vec<&Value> = seen
        .iter()
        .filter(|(tag, _)| tag == "filesystem.getMetadata")
        .map(|(_, payload)| &payload["paths"])
        .collect();
    assert_eq!(checked, [&json!([format!("{BOUND}/README.md")])]);
    assert!(
        seen.iter().any(|(tag, p)| tag == "projects.readFile"
            && p["cwd"] == BOUND
            && p["relativePath"] == "README.md"),
        "{seen:?}"
    );
    assert!(!seen.iter().any(|(tag, _)| tag == "projects.searchEntries"));
    let opened = Some(PanelSurface::File("README.md".to_owned()));
    wait_until(cx, "README.md opening", |cx| {
        active_surface(cx, &app) == opened
    });
    assert_eq!(active_surface(cx, &app), opened);

    // A missing file: one check in the bound folder, no search, and a note.
    click_chat_link(cx, &app, "docs/missing.md");
    let seen = wait_for_tag(cx, &primary_requests, "filesystem.getMetadata");
    assert_eq!(
        seen.iter()
            .map(|(tag, p)| (tag.as_str(), p["paths"].clone()))
            .collect::<Vec<_>>(),
        [(
            "filesystem.getMetadata",
            json!([format!("{BOUND}/docs/missing.md")])
        )],
        "no project root, no search: {seen:?}"
    );
    let missing = Some("File not found: docs/missing.md");
    wait_until(cx, "the missing-file note", |cx| {
        chat_error(cx, &app).as_deref() == missing
    });
    assert_eq!(
        chat_error(cx, &app).as_deref(),
        Some("File not found: docs/missing.md")
    );

    // A folder link opens the Files tree without asking the server.
    click_chat_link(cx, &app, "docs/");
    settle(cx);
    assert!(
        heard(&primary_requests)
            .iter()
            .all(|(tag, _)| tag != "filesystem.getMetadata")
    );
    cx.read(|cx| {
        assert_eq!(
            app.read(cx).right_panel_tabs().active(),
            Some(&PanelSurface::Kind(RightPanelTab::Files))
        );
    });

    // Reopen: away to another thread and back, then the same shell again (a restart restores
    // it): the bound folder each time.
    // `thread-pinned` lists its own folder; that listing lands before the bound thread shows
    // again, so it is never counted as the reopened thread's.
    cx.update(|cx| app.update(cx, |app, cx| app.select_thread("thread-pinned", cx)));
    render_frames(cx, window);
    let mut away = Vec::new();
    wait_until(cx, "thread-pinned's folder listing", |cx| {
        away.extend(listed(&primary_requests));
        let (root, rows, _) = tree(cx, &app);
        root.is_some_and(|root| root != BOUND && away.contains(&root)) && rows == PRIMARY_FILES
    });
    settle(cx);
    let _ = heard(&primary_requests);
    show_bound_local_thread(cx, window, &app, Some(BOUND));
    let mut reopened = Vec::new();
    wait_until(cx, "the reopened thread's folder listing", |cx| {
        reopened.extend(listed(&primary_requests));
        tree(cx, &app).1 == PRIMARY_FILES && reopened.iter().any(|cwd| cwd == BOUND)
    });
    settle(cx);
    reopened.extend(listed(&primary_requests));
    assert_eq!(tree(cx, &app).0.as_deref(), Some(BOUND));
    assert!(
        !reopened.is_empty() && reopened.iter().all(|cwd| cwd == BOUND),
        "the reopened thread lists only its folder: {reopened:?}"
    );
}

/// An agent's `files_reveal` on a bound thread reads the file in the bound folder, with its
/// owner, relative-path and excerpt checks unchanged.
#[gpui_kit::test]
fn an_agents_files_reveal_reads_the_bound_folder(cx: &mut TestAppContext) {
    use conn_contract::source::{FilesAction, SourceLines};
    cx.executor().allow_parking();
    let (window, app, primary_requests, _agent_requests) = mount_with_agent(cx);
    show_bound_local_thread(cx, window, &app, Some(BOUND));
    wait_for_rows(cx, &app, PRIMARY_FILES);
    // The primary server confirmed who it is, so its agents' panel requests are served.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.learn_primary_environment_for_test("nick", cx)
        })
    });
    render_frames(cx, window);
    let _ = heard(&primary_requests);
    let reveal = |cx: &mut TestAppContext, path: &str| {
        let request = panel_request(json!({
            "requestId": "req-reveal",
            "threadId": "thread-selected",
            "panel": "files",
            "focusWindow": false,
        }));
        let mut answer = cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.dispatch_files_action_for_test(
                    request,
                    Some(FilesAction::Reveal {
                        path: path.to_owned(),
                        lines: SourceLines {
                            start_line: 1,
                            end_line: 1,
                        },
                        excerpt: "# Agents".to_owned(),
                    }),
                    None,
                    cx,
                )
            })
        });
        for _ in 0..300 {
            render_frames(cx, window);
            if let Ok(reply) = answer.try_recv() {
                return reply;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("the reveal is answered");
    };
    let response = reveal(cx, "README.md");
    assert!(response.panel.ok, "{:?}", response.panel.error);
    let read = heard(&primary_requests);
    assert!(
        read.iter().any(|(tag, p)| tag == "projects.readFile"
            && p["cwd"] == BOUND
            && p["relativePath"] == "README.md"),
        "{read:?}"
    );
    // A path outside the folder is still refused.
    let response = reveal(cx, "../secrets.txt");
    assert!(!response.panel.ok);
}

/// A binding stored as `Some("")` (a malformed or non-string value decodes as one) is refused:
/// Files lists nothing and says why, and a chat link opens nothing. Neither the project root
/// nor the scratch folder is ever listed, checked or read instead.
#[gpui_kit::test]
fn an_empty_binding_is_refused_and_never_falls_back_to_scratch(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (window, app, primary_requests, agent_requests) = mount_with_agent(cx);
    cx.update(|cx| {
        app.update(cx, |app, _| {
            app.set_scratch_project_for_test(Some("proj-parity"))
        })
    });
    show_bound_local_thread(cx, window, &app, Some(""));
    settle(cx);
    let (root, rows, status) = tree(cx, &app);
    assert_eq!(root, None, "no folder at all");
    assert!(rows.is_empty());
    assert_eq!(status, Some(conn_panel_files::FOLDER_REFUSED));
    assert_eq!(
        cx.read(|cx| app
            .read(cx)
            .chat_for_test()
            .read(cx)
            .workspace_root()
            .map(str::to_owned)),
        None
    );

    for link in ["README.md", "docs/", "/etc/hosts"] {
        click_chat_link(cx, &app, link);
        settle(cx);
        assert_eq!(
            chat_error(cx, &app).as_deref(),
            Some("This thread's folder binding is not valid."),
            "{link}"
        );
    }
    let primary = heard(&primary_requests);
    assert!(
        primary.is_empty(),
        "nothing is asked of any folder: {primary:?}"
    );
    assert!(heard(&agent_requests).is_empty());
}

/// A linked Conn Server's bound thread browses and links into its folder on that machine. This
/// Mac's server is never asked, and the project's file of the same name never opens.
#[gpui_kit::test]
fn a_linked_bound_thread_browses_its_folder_on_its_machine(cx: &mut TestAppContext) {
    const LINKED_BOUND: &str = "/home/orbit/bound-notes";
    cx.executor().allow_parking();
    let (window, app, primary_requests, agent_requests) = mount_with_agent(cx);
    let bind = |cx: &mut TestAppContext, folder: Option<&str>| {
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                let mut shell = linked_mini_shell(AGENT_HOME, THREAD_TITLE);
                shell.threads[0].folder_path = folder.map(str::to_owned);
                app.add_linked_shell_for_test("agent", "agent", shell, cx);
                app.set_linked_scratch_root_for_test("agent", AGENT_HOME);
            })
        });
        let thread = linked_thread(cx, &app);
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.select_thread(&thread, cx);
                app.select_right_panel_tab(RightPanelTab::Files, cx);
            })
        });
        render_frames(cx, window);
    };

    bind(cx, Some(LINKED_BOUND));
    wait_for_rows(cx, &app, AGENT_FILES);
    settle(cx);
    assert_eq!(tree(cx, &app).0.as_deref(), Some(LINKED_BOUND));
    assert_eq!(listed(&agent_requests), [LINKED_BOUND]);

    click_chat_link(cx, &app, "AGENTS.md");
    let seen = wait_for_tag(cx, &agent_requests, "projects.readFile");
    let checked: Vec<&Value> = seen
        .iter()
        .filter(|(tag, _)| tag == "filesystem.getMetadata")
        .map(|(_, p)| &p["paths"])
        .collect();
    assert_eq!(checked, [&json!([format!("{LINKED_BOUND}/AGENTS.md")])]);
    assert!(
        seen.iter()
            .any(|(tag, p)| tag == "projects.readFile" && p["cwd"] == LINKED_BOUND)
    );
    assert!(!seen.iter().any(|(tag, _)| tag == "projects.searchEntries"));

    // Reopened (the linked shell listed again, as a restored snapshot is): still the folder.
    bind(cx, Some(LINKED_BOUND));
    settle(cx);
    assert_eq!(tree(cx, &app).0.as_deref(), Some(LINKED_BOUND));

    // An empty binding on the linked Conn Server: no folder there either, never `/home/orbit`.
    let _ = heard(&agent_requests);
    bind(cx, Some(""));
    settle(cx);
    let (root, _, status) = tree(cx, &app);
    assert_eq!(root, None);
    assert_eq!(status, Some(conn_panel_files::FOLDER_REFUSED));
    assert!(listed(&agent_requests).is_empty());
    let primary = heard(&primary_requests);
    assert!(
        primary
            .iter()
            .all(|(_, p)| p["cwd"] != LINKED_BOUND && p["cwd"] != AGENT_HOME),
        "{primary:?}"
    );
}

/// A new No project thread is a draft on the server's scratch project, which the shell lists
/// only later. Files already has its folder: the server's scratch folder.
#[gpui_kit::test]
fn a_no_project_draft_browses_the_scratch_folder_before_the_shell_lists_it(
    cx: &mut TestAppContext,
) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_scratch_project_for_test(Some("proj-scratch"));
            app.set_scratch_root_for_test("/Users/nick/.conn/scratch");
            app.open_project_draft("proj-scratch".to_owned(), None, cx);
            app.select_right_panel_tab(RightPanelTab::Files, cx);
        })
    });
    render_frames(cx, window);
    cx.read(|cx| {
        assert_eq!(
            app.read(cx).right_panel_tabs().active(),
            Some(&PanelSurface::Kind(RightPanelTab::Files))
        );
    });
    assert_eq!(
        tree(cx, &app).0.as_deref(),
        Some("/Users/nick/.conn/scratch")
    );
}

/// Another Mac opens a file at a line in the thread on screen while its panel is closed, then at
/// another line. When the panel shows, the file is at the last one, and the keyboard never moved.
#[gpui_kit::test]
fn a_line_from_another_mac_waits_for_the_panel_to_show(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (url, _requests) = spawn_files_server(&["notes.txt"]);
    let server = crate::live::StartupServer {
        config: config(url),
        orbit_server_id: None,
        label: None,
    };
    let (window, app) = mount_app_with_server(cx, Some(server));
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            let mut shell = kitchen_sink_shell();
            shell.synchronized = true;
            app.set_shell(shell, cx);
            app.learn_primary_environment_for_test("env", cx);
            app.select_thread("thread-selected", cx);
        });
    });
    render_frames(cx, window);
    let open_at = |cx: &mut TestAppContext, version: i64, line: u32| {
        let mut fetch = crate::orbit_sync::tests::panel_fetch(7, version, json!([]));
        let tabs = json!({"schema": 1, "threads": [{
            "environmentId": "env", "threadId": "thread-selected", "selected": "notes",
            "tabs": [{"id": "notes", "kind": "file",
                "destination": {"type": "file", "path": "notes.txt", "line": line}}],
        }]});
        let settings = fetch.settings.as_mut().expect("settings");
        settings.document.insert("threadTabs".to_owned(), tabs);
        cx.update(|cx| app.update(cx, |app, cx| app.finish_orbit_fetch_for_test(fetch, cx)));
        render_frames(cx, window);
    };
    let marked = |cx: &mut TestAppContext| {
        cx.read(|cx| {
            let panel = app.read(cx).right_panel_for_test().read(cx);
            panel.files_for_test().read(cx).marked_text_for_test(cx)
        })
    };
    let focused = |cx: &mut TestAppContext| {
        cx.update_window(window, |_, window, cx| window.focused(cx))
            .expect("the window is open")
    };
    let wait_for_mark = |cx: &mut TestAppContext, line: &str| {
        for _ in 0..300 {
            render_frames(cx, window);
            if marked(cx).is_some_and(|text| text.trim_end() == line) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("`{line}` was not marked: {:?}", marked(cx));
    };
    let toggle = |cx: &mut TestAppContext| {
        cx.update(|cx| app.update(cx, |app, cx| app.toggle_right_panel(cx)));
        render_frames(cx, window);
    };
    // The user is writing a message.
    super::type_into_composer(cx, window, &app, "hello");
    let keyboard = focused(cx);
    assert!(keyboard.is_some());
    open_at(cx, 2, 3);
    open_at(cx, 3, 2);
    assert!(!cx.read(|cx| app.read(cx).layout().right_panel_open));
    assert_eq!(marked(cx), None);
    assert_eq!(focused(cx), keyboard);
    toggle(cx);
    wait_for_mark(cx, "second");
    assert_eq!(focused(cx), keyboard);
    // Shown again it stays where the reader is; the next line from elsewhere counts.
    toggle(cx);
    open_at(cx, 4, 3);
    toggle(cx);
    wait_for_mark(cx, "third");
}

/// Hub with one Markdown document. Its second read waits for `late`.
struct OneOrbitDocument {
    late: std::cell::RefCell<Option<tokio::sync::oneshot::Receiver<()>>>,
    reads: std::cell::Cell<usize>,
}

impl conn_panel_files::OrbitDocumentSource for OneOrbitDocument {
    fn load(
        &self,
        _: conn_state::OrbitDocumentRef,
    ) -> conn_panel_files::LocalFuture<Result<conn_panel_files::OrbitDocumentView, String>> {
        let read = self.reads.get() + 1;
        self.reads.set(read);
        let late = (read > 1).then(|| self.late.borrow_mut().take()).flatten();
        Box::pin(async move {
            if let Some(late) = late {
                let _ = late.await;
            }
            Ok(conn_panel_files::OrbitDocumentView {
                name: "Guide.md".into(),
                path: "Plans/Guide.md".into(),
                revision: read as i64,
                media_type: "text/markdown".into(),
                content: conn_panel_files::OrbitDocumentContent::Text("# From Orbit\n".into()),
            })
        })
    }

    fn load_image(
        &self,
        _: String,
    ) -> conn_panel_files::LocalFuture<Result<(&'static str, Vec<u8>), String>> {
        Box::pin(async { Err("no pictures".into()) })
    }
}

/// A workspace file opened from an Orbit document shows its own loading state for as long as
/// its read takes: the document's text never stands under the workspace's crumbs, and More
/// actions is about the file. The document's late refresh and then the read change nothing else.
#[gpui_kit::test]
fn a_file_opened_from_an_orbit_document_never_shows_the_document_as_its_own(
    cx: &mut TestAppContext,
) {
    cx.executor().allow_parking();
    let reads = Arc::new(tokio::sync::Semaphore::new(0));
    let (url, requests) = spawn_files_server_with(PRIMARY_FILES, Some(reads.clone()));
    let (window, app) = mount_app_with_server(
        cx,
        Some(crate::live::StartupServer {
            config: config(url),
            label: Some("nick".to_owned()),
            orbit_server_id: Some("nick".to_owned()),
        }),
    );
    let (release_document, late) = tokio::sync::oneshot::channel();
    let files = cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.select_thread("thread-selected", cx);
        });
        let files = app
            .read(cx)
            .right_panel_for_test()
            .read(cx)
            .files_for_test();
        files.update(cx, |files, _| {
            files.set_orbit_document_source(std::rc::Rc::new(OneOrbitDocument {
                late: std::cell::RefCell::new(Some(late)),
                reads: std::cell::Cell::default(),
            }));
        });
        files
    });
    render_frames(cx, window);
    wait_for_rows(cx, &app, PRIMARY_FILES);

    let document = conn_state::OrbitDocumentRef::new("orbit", 341).expect("a document");
    let show = |cx: &mut TestAppContext, surface: PanelSurface| {
        cx.update(|cx| {
            app.update(cx, |app, cx| app.select_right_panel_surface(surface, cx));
        });
    };
    let shown = |cx: &mut TestAppContext| cx.read(|cx| files.read(cx).preview_for_test());
    show(cx, PanelSurface::OrbitDocument(document));
    wait_until(cx, "the document showing", |cx| shown(cx).0 == "text");
    render_frames(cx, window);
    // Its refresh is still on its way when the file opens.
    cx.update_window(window, |_, window, cx| {
        window.click("files-orbit-refresh", cx);
        window.render_frame(cx);
        assert!(window.try_find("files-orbit-header").is_some());
        assert_eq!(files.read(cx).preview_for_test().1, "# From Orbit\n");
    })
    .expect("window");

    let loading = ("loading", "notes.txt".to_owned());
    let assert_loading = |cx: &mut TestAppContext| {
        assert_eq!(shown(cx), loading);
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            for gone in [
                "files-orbit-header",
                "files-orbit-refresh",
                "files-file-controls",
            ] {
                assert!(window.try_find(gone).is_none(), "{gone}");
            }
            let crumb = |index: usize| {
                window.try_find(gpui_kit::SharedString::from(format!("files-crumb-{index}")))
            };
            assert!(crumb(1).is_some() && crumb(2).is_none(), "project, file");
        })
        .expect("window");
    };
    show(cx, PanelSurface::File("notes.txt".to_owned()));
    // From the first frame on.
    assert_loading(cx);
    let mut heard_read = false;
    wait_until(cx, "the read reaching the server", |_| {
        heard_read |= heard(&requests).iter().any(|(tag, payload)| {
            tag == "projects.readFile" && payload["relativePath"] == "notes.txt"
        });
        heard_read
    });
    assert_loading(cx);
    // More actions is about the requested file, never empty.
    cx.update_window(window, |_, window, cx| {
        window.click("files-preview-more-btn", cx);
        window.render_frame(cx);
        assert!(window.try_find("files-row-menu-copy-relative").is_some());
        window.click("files-row-menu-copy-relative", cx);
        let copied = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(copied.as_deref(), Some("notes.txt"));
    })
    .expect("window");

    release_document.send(()).expect("the refresh still waits");
    settle(cx);
    assert_loading(cx);

    reads.add_permits(1);
    wait_until(cx, "the file showing", |cx| shown(cx).0 == "text");
    assert_eq!(shown(cx).1, FILE_TEXT);
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("files-orbit-header").is_none());
        assert!(files.read(cx).orbit_document().is_none());
    })
    .expect("window");
    assert_eq!(
        active_surface(cx, &app),
        Some(PanelSurface::File("notes.txt".to_owned()))
    );
}
