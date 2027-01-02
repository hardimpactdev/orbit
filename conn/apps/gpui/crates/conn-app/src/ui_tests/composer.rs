//! Composer tests: popups, new threads, attachments, the context strip, pending questions and secrets.

use std::time::Duration;

use conn_client::{ClientEvent, Connection, ConnectionStatus, Credential, ServerConfig};
use conn_state::TimelineEntry;
use futures::{SinkExt as _, StreamExt as _};
use gpui_kit::test::{TestEventExt as _, TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{AppContext as _, MouseButton, TestAppContext, Window};
use serde_json::json;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

use crate::live::RT;

use super::{
    TEST_WINDOW_HEIGHT, center_by_label_contains, click_row, has_label, kitchen_sink_shell,
    kitchen_sink_thread, mount_app, mount_app_with_server, mount_with_agent_node,
    mount_with_right_panel, render_twice, spawn_scratch_server, two_project_shell, wait_for_tag,
};

#[gpui_kit::test]
fn composer_popups_model_picker_and_plan_mode_render_cleanly(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_thread_for_test("thread-selected".to_owned(), kitchen_sink_thread(), cx);
        });
    });

    let _ = cx.update_window(window, |_, window, cx| {
        let picker_pt = center_by_label_contains(window, cx, "claude-sonnet-4-6");
        window.pointer_move(picker_pt, None, cx);
        window.pointer_down(picker_pt, MouseButton::Left, cx);
        window.pointer_up(picker_pt, MouseButton::Left, cx);
        window.render_frame(cx);
    });
    cx.run_until_parked();
    let _ = cx.update_window(window, |_, window, cx| {
        window.press("escape", cx);
        window.render_frame(cx);
    });
    cx.run_until_parked();
    let _ = cx.update_window(window, |_, window, cx| {
        // Default mode hides the Build/Plan chip in the footer (Conn `ComposerControlsBar`);
        // entering Plan mode surfaces the active Plan badge, and clicking it exits back to default.
        let chat = app.read(cx).chat_for_test();
        let composer = chat.read(cx).composer_for_test();
        composer.update(cx, |c, cx| c.toggle_interaction_mode(cx));
        window.render_frame(cx);
        let plan_pt = center_by_label_contains(window, cx, "plan mode");
        window.pointer_move(plan_pt, None, cx);
        window.pointer_down(plan_pt, MouseButton::Left, cx);
        window.pointer_up(plan_pt, MouseButton::Left, cx);
        window.render_frame(cx);
        assert!(
            !has_label(
                window,
                cx,
                "Plan mode. Click to return to normal build mode"
            ),
            "clicking active Plan badge must return to default mode and hide the chip"
        );
    });
}

/// The launch connection asks for the provider catalog, or the composer's picker stays empty
/// until the user switches servers. With no primary agent Node in the fleet (or Orbit off),
/// General opens on the primary connection.
#[gpui_kit::test]
async fn new_thread_uses_the_primary_scratch_project_and_launches_the_first_message(
    cx: &mut TestAppContext,
) {
    cx.executor().allow_parking();
    let (http_base_url, tags_rx, mut launch_rx) = spawn_scratch_server("primary-scratch");
    let (window, app) = mount_app_with_server(
        cx,
        Some(crate::live::StartupServer {
            config: ServerConfig {
                http_base_url,
                credential: Credential::Bearer("test-token".to_owned()),
            },
            label: None,
            orbit_server_id: None,
        }),
    );

    wait_for_tag(&tags_rx, "subscribeServerConfig");

    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(two_project_shell(), cx);
            app.set_thread_for_test("thread-selected".to_owned(), kitchen_sink_thread(), cx);
        });
    });
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        let filter = window.find_by_label("Filter by project").bounds();
        let new_thread = window.find_by_label("New thread").bounds();
        // One group, 2px apart (`chrome::bar_group`).
        assert_eq!(filter.right() + gpui_kit::px(2.0), new_thread.left());
    })
    .expect("sidebar actions");
    click_row(cx, window, "New thread", MouseButton::Left);
    cx.condition(&app, |app, _| app.open_draft_for_test().is_some())
        .await;
    assert_eq!(
        cx.read(|cx| app.read(cx).open_draft_for_test().expect("General draft").1),
        "primary-scratch"
    );
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window
                .try_find_by_label("What should we work on?")
                .is_some()
        );
        assert!(window.try_find_by_label("Thread context").is_none());
        app.update(cx, |app, cx| {
            app.select_model("codex", "test-model", None, cx);
            app.send_prompt("Help with Mini".into(), cx);
        });
    })
    .expect("send in draft");
    let launch = launch_rx.recv().await.expect("launch request");
    assert_eq!(launch["projectId"], "primary-scratch");
    assert_eq!(launch["workspaceStrategy"], json!({"type":"root"}));
    assert_eq!(launch["modelSelection"]["model"], "test-model");
    assert_eq!(launch["initialMessage"]["text"], "Help with Mini");
}

/// The fleet's primary agent Node is connected as a linked environment: New thread opens
/// General there and the first message launches on its connection, while the primary connection
/// (another Node) stays the app's own.
#[gpui_kit::test]
async fn new_thread_starts_general_on_the_primary_agent_node(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (primary_url, primary_tags, mut primary_launch) = spawn_scratch_server("nick-scratch");
    let (agent_url, agent_tags, mut agent_launch) = spawn_scratch_server("agent-scratch");
    let (window, app) = mount_with_agent_node(cx, primary_url, &primary_tags, agent_url);
    wait_for_tag(&agent_tags, "subscribeServerConfig");
    for _ in 0..200 {
        cx.run_until_parked();
        if cx.read(|cx| app.read(cx).linked_connected_for_test("agent")) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    let start = cx
        .update_window(window, |_, window, cx| {
            app.update(cx, |app, cx| app.start_general_draft(Some(window), cx))
        })
        .expect("test window");
    let draft_id = start.await.expect("opened General draft");
    assert_eq!(
        cx.read(|cx| app.read(cx).open_draft_for_test()),
        Some((draft_id, "agent-scratch".to_owned()))
    );
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_model("codex", "test-model", None, cx);
            app.send_prompt("Help with Mini".into(), cx);
        })
    });
    let launch = agent_launch.recv().await.expect("launch on the agent Node");
    assert_eq!(launch["projectId"], "agent-scratch");
    assert_eq!(launch["initialMessage"]["text"], "Help with Mini");
    assert!(primary_launch.try_recv().is_err());
    assert!(
        primary_tags
            .try_iter()
            .all(|tag| tag != "projects.ensureScratch"),
        "the primary connection makes no General project"
    );
    // Before the agent's shell lists the new thread, follow-ups still go to the agent Node.
    let mut owner = None;
    for _ in 0..200 {
        cx.run_until_parked();
        owner = cx.read(|cx| {
            app.read(cx)
                .linked_environment_of_thread("agent-scratch-thread")
                .map(str::to_owned)
        });
        if owner.is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(owner.as_deref(), Some("agent"));
}

/// Gives answers that must change nothing the time to arrive.
fn let_answers_land(cx: &mut TestAppContext) {
    for _ in 0..20 {
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// What a [`Machine`] does with an upload.
#[derive(Clone, Copy, PartialEq, Eq)]
enum UploadAnswer {
    Store,
    Fail,
    /// No answer, so the file stays uploading.
    Hang,
}

/// A loopback Conn Server of one fleet Node: its own General project (`<name>-scratch`), one
/// model (`<name>-model`) and attachment ids (`<name>-file`). It records what reached it.
struct Machine {
    name: &'static str,
    url: url::Url,
    tags: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    launches: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    /// `projects.ensureScratch` waits while this is set.
    hold_scratch: tokio::sync::watch::Sender<bool>,
    /// `orchestration.launchThread` waits while this is set.
    hold_launch: tokio::sync::watch::Sender<bool>,
    /// The machine is off: its connections end and new ones get no answer.
    down: tokio::sync::watch::Sender<bool>,
    /// The message `orchestration.launchThread` fails with.
    refuse_launch: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    uploads: std::sync::Arc<std::sync::Mutex<UploadAnswer>>,
}

impl Machine {
    fn start(name: &'static str) -> Self {
        let (hold_scratch, held) = tokio::sync::watch::channel(false);
        let (hold_launch, launch_held) = tokio::sync::watch::channel(false);
        let (down, is_down) = tokio::sync::watch::channel(false);
        let listener = RT
            .block_on(TcpListener::bind("127.0.0.1:0"))
            .expect("bind loopback listener");
        let addr = listener.local_addr().expect("listener addr");
        let machine = Self {
            name,
            url: url::Url::parse(&format!("http://{addr}")).expect("loopback URL"),
            tags: std::sync::Arc::default(),
            launches: std::sync::Arc::default(),
            hold_scratch,
            hold_launch,
            down,
            refuse_launch: std::sync::Arc::default(),
            uploads: std::sync::Arc::new(std::sync::Mutex::new(UploadAnswer::Store)),
        };
        let (tags, launches) = (machine.tags.clone(), machine.launches.clone());
        let (refuse_launch, uploads) = (machine.refuse_launch.clone(), machine.uploads.clone());
        RT.spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                if *is_down.borrow() {
                    continue;
                }
                let (tags, launches) = (tags.clone(), launches.clone());
                let (refuse_launch, uploads) = (refuse_launch.clone(), uploads.clone());
                let (mut held, mut is_down) = (held.clone(), is_down.clone());
                let mut launch_held = launch_held.clone();
                tokio::spawn(async move {
                    let mut head = [0u8; 4096];
                    let Ok(read) = tcp.peek(&mut head).await else {
                        return;
                    };
                    if head[..read].starts_with(b"POST ") {
                        let answer = *uploads.lock().expect("uploads");
                        return answer_upload(tcp, answer).await;
                    }
                    let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                        return;
                    };
                    loop {
                        let text = tokio::select! {
                            _ = is_down.wait_for(|down| *down) => return,
                            message = ws.next() => match message {
                                Some(Ok(Message::Text(text))) => text,
                                Some(Ok(_)) => continue,
                                _ => return,
                            },
                        };
                        for frame in conn_ws::decode_client_message(&text).unwrap_or_default() {
                            let conn_ws::FromClient::Request(req) = frame else {
                                continue;
                            };
                            tags.lock().expect("tags").push(req.tag.clone());
                            let exit = match req.tag.as_str() {
                                "subscribeServerConfig" => {
                                    let chunk = conn_ws::FromServer::Chunk {
                                        request_id: req.id,
                                        values: vec![machine_config(name)],
                                    };
                                    let _ = ws
                                        .send(Message::Text(
                                            conn_ws::encode_server_frame(&chunk).into(),
                                        ))
                                        .await;
                                    continue;
                                }
                                "projects.ensureScratch" => {
                                    let _ = held.wait_for(|held| !*held).await;
                                    conn_ws::Exit::success(
                                        json!({"projectId": format!("{name}-scratch")}),
                                    )
                                }
                                "orchestration.launchThread" => {
                                    launches.lock().expect("launches").push(req.payload);
                                    let _ = launch_held.wait_for(|held| !*held).await;
                                    match refuse_launch.lock().expect("refusal").clone() {
                                        Some(message) => {
                                            conn_ws::Exit::fail(json!({"message": message}))
                                        }
                                        None => conn_ws::Exit::success(
                                            json!({"threadId": format!("{name}-thread")}),
                                        ),
                                    }
                                }
                                "orchestration.dispatchCommand" => {
                                    conn_ws::Exit::success(json!({"sequence": 1}))
                                }
                                "attachments.createUploadUrl" => conn_ws::Exit::success(json!({
                                    "attachmentId": format!("{name}-file"),
                                    "relativeUrl": format!("/api/attachments/upload/{name}"),
                                    "expiresAt": 1_900_000_000_000_i64,
                                })),
                                _ => continue,
                            };
                            let reply = conn_ws::FromServer::Exit {
                                request_id: req.id,
                                exit,
                            };
                            let _ = ws
                                .send(Message::Text(conn_ws::encode_server_frame(&reply).into()))
                                .await;
                        }
                    }
                });
            }
        });
        machine
    }

    fn launches(&self) -> Vec<serde_json::Value> {
        self.launches.lock().expect("launches").clone()
    }

    fn saw(&self, tag: &str) -> usize {
        let tags = self.tags.lock().expect("tags");
        tags.iter().filter(|seen| *seen == tag).count()
    }

    fn config(&self) -> ServerConfig {
        ServerConfig {
            http_base_url: self.url.clone(),
            credential: Credential::Bearer("test-token".to_owned()),
        }
    }
}

async fn answer_upload(mut tcp: tokio::net::TcpStream, answer: UploadAnswer) {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let Ok(read @ 1..) = tcp.read(&mut buf).await else {
            return;
        };
        raw.extend_from_slice(&buf[..read]);
        // Every file here is the five bytes `hello`.
        if raw.ends_with(b"hello") {
            break;
        }
    }
    let status = match answer {
        UploadAnswer::Store => "200 OK",
        UploadAnswer::Fail => "500 Internal Server Error",
        UploadAnswer::Hang => return std::future::pending().await,
    };
    let reply = format!("HTTP/1.1 {status}\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{{}}");
    let _ = tcp.write_all(reply.as_bytes()).await;
}

/// The config snapshot of machine `name`: one provider with one model, and a scratch root.
fn machine_config(name: &str) -> serde_json::Value {
    let mut event: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../../crates/conn-state/tests/fixtures/server-config-snapshot.json"
    ))
    .expect("fixture is JSON");
    let config = &mut event["config"];
    config["environment"]["environmentId"] = json!(format!("{name}-own-id"));
    config["scratchWorkspaceRoot"] = json!(format!("/scratch/{name}"));
    let providers = config["providers"].as_array_mut().expect("providers");
    providers.truncate(1);
    let models = providers[0]["models"].as_array_mut().expect("models");
    models.truncate(1);
    models[0]["slug"] = json!(format!("{name}-model"));
    models[0]["name"] = json!(format!("Model of {name}"));
    event
}

/// The fleet: `(server id, name, address, is the primary agent)` for each Node, and an Instance.
fn fleet_of(nodes: &[(&str, &Machine, bool)]) -> conn_desktop::orbit::OrbitFleet {
    use conn_desktop::orbit::{OrbitFleet, OrbitServerTarget, OrbitTargetKind, OrbitTargetStatus};
    let target = |id: &str, label: &str, url: &str, kind| OrbitServerTarget {
        server_id: id.to_owned(),
        label: label.to_owned(),
        url: url.to_owned(),
        server_version: None,
        registered_by: None,
        status: OrbitTargetStatus::Registered,
        cleanup_pending: false,
        kind,
    };
    let mut targets: Vec<OrbitServerTarget> = nodes
        .iter()
        .map(|(id, machine, agent)| {
            let kind = OrbitTargetKind::Node {
                node_name: machine.name.to_owned(),
                roles: if *agent {
                    vec!["agent".to_owned()]
                } else {
                    Vec::new()
                },
                is_primary_agent: *agent,
            };
            target(id, machine.name, machine.url.as_str(), kind)
        })
        .collect();
    targets.push(target(
        "srv-instance",
        "task-copy",
        "http://127.0.0.1:9/",
        OrbitTargetKind::Instance {
            instance_id: 7,
            instance_name: "task-copy".to_owned(),
            project_id: None,
            project_name: None,
            project_slug: None,
            node_name: Some("agent".to_owned()),
            instance_url: None,
            power_state: None,
        },
    ));
    OrbitFleet::from_targets(targets, None)
}

/// The app on primary connection `nodes[0]`, with that fleet and every Node of `linked` connected.
struct FleetApp {
    window: gpui_kit::AnyWindowHandle,
    app: gpui_kit::Entity<crate::app::ConnMacApp>,
}

impl FleetApp {
    fn mount(cx: &mut TestAppContext, nodes: &[(&str, &Machine, bool)], linked: &[&str]) -> Self {
        cx.executor().allow_parking();
        let (primary_id, primary, _) = nodes[0];
        let (window, app) = mount_app_with_server(
            cx,
            Some(crate::live::StartupServer {
                config: primary.config(),
                label: Some(primary.name.to_owned()),
                orbit_server_id: Some(primary_id.to_owned()),
            }),
        );
        let this = Self { window, app };
        this.wait(cx, "the primary connection", |app, _| {
            app.primary_connected_for_test()
        });
        cx.update(|cx| {
            this.app.update(cx, |app, cx| {
                app.set_shell(two_project_shell(), cx);
                app.set_fleet_for_test(fleet_of(nodes));
                for (id, machine, _) in nodes.iter().filter(|(id, ..)| linked.contains(id)) {
                    app.connect_linked_for_test(id, machine.config(), cx);
                }
            });
        });
        for id in linked {
            this.wait(cx, "a linked machine", |app, _| {
                app.linked_connected_for_test(id) && app.environment_catalog(Some(id)).is_some()
            });
        }
        this
    }

    fn wait(
        &self,
        cx: &mut TestAppContext,
        what: &str,
        done: impl Fn(&crate::app::ConnMacApp, &gpui_kit::App) -> bool,
    ) {
        let reached = pump_until(cx, |cx| cx.read(|cx| done(self.app.read(cx), cx)));
        assert!(
            reached,
            "timed out waiting for {what}; draft {:?}, error {:?}, labels {:?}",
            self.draft(cx),
            self.error(cx),
            self.labels(cx),
        );
    }

    /// The labels of the machine chip and the open menu's rows, sorted.
    fn labels(&self, cx: &mut TestAppContext) -> Vec<String> {
        cx.update_window(self.window, |_, window, cx| {
            window.render_frame(cx);
            window.render_frame(cx);
            let mut labels: Vec<String> = window
                .elements()
                .iter()
                .filter_map(|element| element.label().map(str::to_owned))
                .filter(|label| label.starts_with("Machine: ") || label.starts_with("Start on "))
                .collect();
            labels.sort();
            labels
        })
        .expect("test window")
    }

    /// The chip's label, without `Machine: `.
    fn chip(&self, cx: &mut TestAppContext) -> Option<String> {
        self.labels(cx)
            .into_iter()
            .find_map(|label| label.strip_prefix("Machine: ").map(str::to_owned))
    }

    fn click(&self, cx: &mut TestAppContext, label: &str) {
        click_row(cx, self.window, label, MouseButton::Left);
        cx.run_until_parked();
    }

    /// Opens the picker and presses the row of the machine `row` names (`studio`, or with its
    /// state, `studio, offline`).
    fn pick(&self, cx: &mut TestAppContext, row: &str) {
        let chip = self.chip(cx).expect("the machine chip");
        self.click(cx, &format!("Machine: {chip}"));
        self.click(cx, &format!("Start on {row}"));
    }

    fn draft(&self, cx: &mut TestAppContext) -> Option<(String, String)> {
        cx.read(|cx| self.app.read(cx).open_draft_for_test())
    }

    fn draft_id(&self, cx: &mut TestAppContext) -> String {
        self.draft(cx).expect("an open draft").0
    }

    fn wait_for_project(&self, cx: &mut TestAppContext, project: &str) {
        self.wait(cx, project, |app, _| {
            app.open_draft_for_test().is_some_and(|(_, p)| p == project)
        });
    }

    fn composer(&self, cx: &mut TestAppContext) -> gpui_kit::Entity<crate::chat::ComposerForTest> {
        let chat = cx.read(|cx| self.app.read(cx).chat_for_test());
        cx.read(|cx| chat.read(cx).composer_for_test())
    }

    fn text(&self, cx: &mut TestAppContext) -> String {
        self.labels(cx);
        let composer = self.composer(cx);
        cx.read(|cx| composer.read(cx).draft_text_for_test(cx))
    }

    fn model(&self, cx: &mut TestAppContext) -> Option<String> {
        let chat = cx.read(|cx| self.app.read(cx).chat_for_test());
        cx.read(|cx| chat.read(cx).current_model_selection(cx))
            .map(|(_, model, _)| model)
    }

    fn error(&self, cx: &mut TestAppContext) -> Option<String> {
        let chat = cx.read(|cx| self.app.read(cx).chat_for_test());
        cx.read(|cx| chat.read(cx).error_for_test())
    }

    fn type_text(&self, cx: &mut TestAppContext, text: &str) {
        super::type_into_composer(cx, self.window, &self.app, text);
        cx.run_until_parked();
    }

    /// Sends the composer's draft as `Enter` does.
    fn send(&self, cx: &mut TestAppContext) {
        let composer = self.composer(cx);
        cx.update_window(self.window, |_, window, cx| {
            window.render_frame(cx);
            composer.update(cx, |composer, cx| composer.submit(window, cx));
        })
        .expect("test window");
        cx.run_until_parked();
    }

    fn press(&self, cx: &mut TestAppContext, keys: &str) {
        let chat = cx.read(|cx| self.app.read(cx).chat_for_test());
        cx.update_window(self.window, |_, window, cx| {
            chat.update(cx, |chat, cx| chat.focus_composer(window, cx));
            window.render_frame(cx);
            window.press(keys, cx);
            window.render_frame(cx);
        })
        .expect("test window");
        cx.run_until_parked();
    }

    fn attach(&self, cx: &mut TestAppContext, name: &str) {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join(name);
        std::fs::write(&path, b"hello").expect("write temp file");
        cx.update_window(self.window, |_, window, cx| {
            window.render_frame(cx);
            self.app.update(cx, |app, cx| {
                app.attach_paths_to_composer(vec![path], window, cx)
            });
        })
        .expect("test window");
    }

    fn files(&self, cx: &mut TestAppContext) -> Vec<String> {
        let composer = self.composer(cx);
        cx.read(|cx| composer.read(cx).attachment_states_for_test())
            .into_iter()
            .map(|(_, state)| state)
            .collect()
    }

    fn wait_for_file(&self, cx: &mut TestAppContext, state: &str) {
        let reached = pump_until(cx, |cx| {
            self.files(cx).iter().any(|file| file.starts_with(state))
        });
        assert!(reached, "no file is {state}: {:?}", self.files(cx));
    }

    /// Opens New thread and waits for the agent's General project.
    fn new_thread(&self, cx: &mut TestAppContext) {
        self.start_new_thread(cx);
        self.wait_for_project(cx, "agent-scratch");
    }

    /// What `⌘N` and the sidebar's New thread do.
    fn start_new_thread(&self, cx: &mut TestAppContext) {
        cx.update_window(self.window, |_, window, cx| {
            self.app.update(cx, |app, cx| {
                app.start_general_draft(Some(window), cx).detach()
            });
            window.render_frame(cx);
        })
        .expect("test window");
        cx.run_until_parked();
    }

    fn assert_refused(&self, cx: &mut TestAppContext, machine: &str, draft: &str, text: &str) {
        let error = self.error(cx).expect("an error");
        assert!(
            error.contains(machine),
            "the error names {machine}: {error}"
        );
        assert_eq!(self.draft_id(cx), draft, "the draft stays open");
        assert_eq!(self.text(cx), text, "the text stays");
        assert!(
            self.chip(cx).is_some_and(|chip| chip.starts_with(machine)),
            "the draft stays on {machine}"
        );
    }
}

/// The first message docks the composer at once, in its place for good: 4px from the thread's card
/// while the server starts the thread and after. The unsent draft stands in the middle.
#[gpui_kit::test]
fn a_launching_thread_docks_its_composer_where_it_stays(cx: &mut TestAppContext) {
    for context_strip in [false, true] {
        let agent = Machine::start("agent");
        let fleet = FleetApp::mount(cx, &[("agent", &agent, true)], &[]);
        cx.update(|cx| {
            fleet.app.update(cx, |app, cx| {
                app.set_persist_composer_context_strip(context_strip, cx);
            });
        });
        fleet.new_thread(cx);
        let place = |cx: &mut TestAppContext| {
            cx.update_window(fleet.window, |_, window, cx| {
                window.render_frame(cx);
                window.render_frame(cx);
                let card = window.find("chat-composer-card").bounds();
                let hero = window.try_find("chat-draft-hero").map(|hero| hero.bounds());
                (card, hero)
            })
            .expect("test window")
        };
        let (card, hero) = place(cx);
        let hero = hero.expect("the unsent draft");
        let (above, below) = (card.top() - hero.top(), hero.bottom() - card.bottom());
        assert!(
            (f32::from(above) - f32::from(below)).abs() <= 2.0,
            "in the middle: {card:?} in {hero:?}"
        );

        agent.hold_launch.send_replace(true);
        cx.update(|cx| {
            fleet
                .app
                .update(cx, |app, cx| app.send_prompt("Start it".into(), cx));
        });
        assert!(pump_until(cx, |_| agent.launches().len() == 1));
        let (launching, hero) = place(cx);
        assert!(hero.is_none(), "the first message shows");
        assert!(fleet.draft(cx).is_some(), "still launching");
        // The card stands 4px from the window, and the composer 4px in it.
        let gap = TEST_WINDOW_HEIGHT - f32::from(launching.bottom());
        let expected = if context_strip { 4.5 + 40.0 } else { 8.0 };
        assert!((gap - expected).abs() <= 0.5, "{gap}px while launching");

        agent.hold_launch.send_replace(false);
        fleet.wait(cx, "the started thread", |app, _| {
            app.open_draft_for_test().is_none()
        });
        let (started, _) = place(cx);
        assert_eq!(started, launching, "the composer does not move");
    }
}

/// An Orbit Hub that answers the held-session reads of `environment` with `answer`, counted.
struct SessionHub {
    environment: String,
    answer: (u16, serde_json::Value),
    reads: std::sync::atomic::AtomicUsize,
}

impl SessionHub {
    /// The Hub hands out a session on `machine`.
    fn session(environment: &str, machine: &Machine) -> std::sync::Arc<Self> {
        Self::install(
            environment,
            200,
            json!({"data": {
                "environment_id": environment,
                "url": machine.url.as_str().trim_end_matches('/'),
                "token_type": "Bearer",
                "access_token": "synthetic-session",
                "expires_at": null,
            }}),
        )
    }

    fn install(environment: &str, status: u16, body: serde_json::Value) -> std::sync::Arc<Self> {
        let hub = std::sync::Arc::new(Self {
            environment: environment.to_owned(),
            answer: (status, body),
            reads: std::sync::atomic::AtomicUsize::new(0),
        });
        crate::orbit_sync::held_session_hub::install(environment, hub.clone());
        hub
    }

    fn reads(&self) -> usize {
        self.reads.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn uninstall(&self) {
        crate::orbit_sync::held_session_hub::clear(&self.environment);
    }
}

impl conn_desktop::orbit::HubTransport for SessionHub {
    fn send(
        &self,
        _request: conn_desktop::orbit::HubRequest,
    ) -> futures::future::BoxFuture<
        '_,
        Result<conn_desktop::orbit::HubResponse, conn_desktop::orbit::HubError>,
    > {
        self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let (status, body) = (self.answer.0, self.answer.1.to_string());
        Box::pin(async move { Ok(conn_desktop::orbit::HubResponse { status, body }) })
    }
}

/// The picker lists the fleet's Nodes, the primary connection among them, by the names Orbit
/// gives their server ids, and no Instance. A fresh draft starts on the agent.
#[gpui_kit::test]
fn new_thread_machine_picker_lists_every_fleet_node(cx: &mut TestAppContext) {
    let (nick, agent, studio) = (
        Machine::start("nick"),
        Machine::start("agent"),
        Machine::start("studio"),
    );
    let nodes = [
        ("srv-1", &nick, false),
        ("srv-2", &agent, true),
        ("srv-3", &studio, false),
    ];
    let ui = FleetApp::mount(cx, &nodes, &["srv-2"]);
    ui.new_thread(cx);
    assert_eq!(ui.labels(cx), ["Machine: agent"]);
    ui.click(cx, "Machine: agent");
    assert_eq!(
        ui.labels(cx),
        [
            "Machine: agent",
            "Start on agent",
            "Start on nick",
            "Start on studio, not connected",
        ]
    );
    ui.press(cx, "escape");
    assert_eq!(ui.labels(cx), ["Machine: agent"], "Escape closes the menu");

    // Without a primary agent (or with Orbit off) there is no choice: New thread stays on the
    // primary connection.
    let nodes = [("srv-1", &nick, false), ("srv-3", &studio, false)];
    cx.update(|cx| {
        ui.app
            .update(cx, |app, _| app.set_fleet_for_test(fleet_of(&nodes)))
    });
    ui.start_new_thread(cx);
    ui.wait_for_project(cx, "nick-scratch");
    assert_eq!(ui.labels(cx), Vec::<String>::new());
    assert!(studio.launches().is_empty() && studio.saw("projects.ensureScratch") == 0);
}

/// A project draft keeps its project until the user picks a machine. The pick makes that same
/// draft General there, with its text, and the project's next draft is another one.
#[gpui_kit::test]
fn new_thread_project_draft_turns_general_only_by_a_machine_pick(cx: &mut TestAppContext) {
    let (nick, agent) = (Machine::start("nick"), Machine::start("agent"));
    let ui = FleetApp::mount(
        cx,
        &[("nick", &nick, false), ("agent", &agent, true)],
        &["agent"],
    );
    let open_project = |cx: &mut TestAppContext| {
        cx.update_window(ui.window, |_, window, cx| {
            ui.app.update(cx, |app, cx| {
                app.open_project_draft("proj-other".to_owned(), Some(window), cx)
            })
        })
        .expect("test window")
    };
    let draft = open_project(cx);
    ui.type_text(cx, "Fix the build");
    assert_eq!(ui.chip(cx).as_deref(), Some("nick"), "where the project is");
    assert_eq!(
        ui.draft(cx),
        Some((draft.clone(), "proj-other".to_owned())),
        "showing the picker changes nothing"
    );

    ui.pick(cx, "agent");
    ui.wait_for_project(cx, "agent-scratch");
    assert_eq!(ui.draft_id(cx), draft, "the same draft");
    assert_eq!(ui.text(cx), "Fix the build");
    assert_ne!(
        open_project(cx),
        draft,
        "the project has its own next draft"
    );
    assert_eq!(ui.text(cx), "");
}

/// A Node this app has no session with yet: the pick reads one from the Hub, connects, makes its
/// General project and shows its catalog. The one launch, and the follow-up, go there.
#[gpui_kit::test]
fn new_thread_picking_an_unlinked_machine_connects_and_launches_only_there(
    cx: &mut TestAppContext,
) {
    let (nick, agent, studio) = (
        Machine::start("nick"),
        Machine::start("agent"),
        Machine::start("studio"),
    );
    let hub = SessionHub::session("srv-unlinked", &studio);
    let ui = FleetApp::mount(
        cx,
        &[
            ("nick", &nick, false),
            ("agent", &agent, true),
            ("srv-unlinked", &studio, false),
        ],
        &["agent"],
    );
    ui.new_thread(cx);
    let draft = ui.draft_id(cx);
    ui.type_text(cx, "Help with studio");
    assert_eq!(ui.model(cx).as_deref(), Some("agent-model"));
    // A choice made on the agent must not follow the draft.
    cx.update(|cx| {
        ui.app.update(cx, |app, cx| {
            let mut options = serde_json::Map::new();
            options.insert("effort".to_owned(), json!("agent-only"));
            app.select_model("codex", "agent-pick", Some(&options), cx);
        })
    });

    ui.pick(cx, "studio, not connected");
    ui.wait_for_project(cx, "studio-scratch");
    ui.wait(cx, "studio's catalog", |app, cx| {
        let chat = app.chat_for_test();
        chat.read(cx)
            .current_model_selection(cx)
            .is_some_and(|(_, model, options)| model == "studio-model" && options.is_none())
    });
    hub.uninstall();
    assert_eq!(hub.reads(), 1);
    assert_eq!(ui.chip(cx).as_deref(), Some("studio"));
    assert_eq!(ui.draft_id(cx), draft);
    assert_eq!(ui.text(cx), "Help with studio");

    ui.send(cx);
    ui.wait(cx, "the thread", |app, _| {
        app.selected_thread_for_test() == Some("studio-thread")
    });
    let launches = studio.launches();
    assert_eq!(launches.len(), 1);
    assert_eq!(launches[0]["projectId"], "studio-scratch");
    assert_eq!(launches[0]["initialMessage"]["text"], "Help with studio");
    assert_eq!(launches[0]["modelSelection"]["model"], "studio-model");
    assert_eq!(launches[0]["modelSelection"]["options"], json!(null));
    assert!(nick.launches().is_empty() && agent.launches().is_empty());

    ui.type_text(cx, "And one more thing");
    ui.send(cx);
    assert!(
        pump_until(cx, |_| studio.saw("orchestration.dispatchCommand") > 0),
        "the follow-up goes to studio"
    );
    assert_eq!(nick.saw("orchestration.dispatchCommand"), 0);
    assert_eq!(agent.saw("orchestration.dispatchCommand"), 0);
    assert_eq!(ui.chip(cx), None, "a launched thread stays where it is");
}

/// Picks made while General projects are still being looked up: a late answer of a machine that
/// was left changes nothing, and Send launches on the last pick, even before its answer.
#[gpui_kit::test]
fn new_thread_only_the_last_picked_machine_launches(cx: &mut TestAppContext) {
    let (nick, agent, studio, mini) = (
        Machine::start("nick"),
        Machine::start("agent"),
        Machine::start("studio"),
        Machine::start("mini"),
    );
    for machine in [&agent, &studio, &mini] {
        machine.hold_scratch.send_replace(true);
    }
    let ui = FleetApp::mount(
        cx,
        &[
            ("nick", &nick, false),
            ("agent", &agent, true),
            ("studio", &studio, false),
            ("mini", &mini, false),
        ],
        &["agent", "studio", "mini"],
    );
    ui.start_new_thread(cx);
    ui.type_text(cx, "Only once");
    assert_eq!(ui.chip(cx).as_deref(), Some("agent"), "usable at once");
    ui.pick(cx, "studio");
    assert!(pump_until(cx, |_| studio.saw("projects.ensureScratch") == 1));
    ui.pick(cx, "mini");
    assert!(pump_until(cx, |_| mini.saw("projects.ensureScratch") == 1));

    agent.hold_scratch.send_replace(false);
    studio.hold_scratch.send_replace(false);
    let_answers_land(cx);
    assert_eq!(
        ui.draft(cx).map(|(_, project)| project).as_deref(),
        Some(""),
        "the machines that were left name no project"
    );
    assert_eq!(ui.model(cx).as_deref(), Some("mini-model"));

    ui.send(cx);
    mini.hold_scratch.send_replace(false);
    ui.wait(cx, "the thread", |app, _| {
        app.selected_thread_for_test() == Some("mini-thread")
    });
    assert_eq!(mini.launches().len(), 1);
    assert_eq!(mini.launches()[0]["projectId"], "mini-scratch");
    assert_eq!(mini.launches()[0]["initialMessage"]["text"], "Only once");
    for machine in [&nick, &agent, &studio] {
        assert!(machine.launches().is_empty(), "{}", machine.name);
    }
}

/// Every fresh General draft starts on the agent: New thread, New thread from the header of a
/// General thread on another machine, and settling or deleting the last such thread. A draft
/// reopened from the sidebar keeps its machine.
#[gpui_kit::test]
fn new_thread_from_general_on_another_machine_starts_on_the_agent(cx: &mut TestAppContext) {
    let (nick, agent, studio) = (
        Machine::start("nick"),
        Machine::start("agent"),
        Machine::start("studio"),
    );
    let ui = FleetApp::mount(
        cx,
        &[
            ("nick", &nick, false),
            ("agent", &agent, true),
            ("studio", &studio, false),
        ],
        &["agent", "studio"],
    );
    ui.new_thread(cx);
    ui.pick(cx, "studio");
    ui.wait_for_project(cx, "studio-scratch");
    ui.type_text(cx, "For studio");
    let on_studio = ui.draft_id(cx);
    ui.new_thread(cx);
    assert_ne!(ui.draft_id(cx), on_studio, "a fresh draft");
    assert_eq!(
        (ui.chip(cx).as_deref(), ui.text(cx).as_str()),
        (Some("agent"), "")
    );
    cx.update_window(ui.window, |_, window, cx| {
        ui.app
            .update(cx, |app, cx| app.open_draft(&on_studio, Some(window), cx))
    })
    .expect("test window");
    assert_eq!(ui.chip(cx).as_deref(), Some("studio"));
    assert_eq!(ui.text(cx), "For studio");

    // General threads on studio, the only ones in the list.
    let general_on_studio = || {
        let mut shell = kitchen_sink_shell();
        shell.projects[0].id = "studio-scratch".to_owned();
        shell.projects[0].title = "No project".to_owned();
        shell.projects[0].workspace_root = "/scratch/studio".to_owned();
        shell.threads.retain(|t| t.id == "thread-selected");
        shell.threads[0].project_id = "studio-scratch".to_owned();
        shell
    };
    let open_thread = |cx: &mut TestAppContext| {
        cx.update(|cx| {
            ui.app.update(cx, |app, cx| {
                app.set_shell(conn_state::ShellState::default(), cx);
                app.add_linked_shell_for_test("studio", "studio", general_on_studio(), cx);
                app.select_thread("thread-selected", cx);
                assert_eq!(
                    app.linked_environment_of_thread("thread-selected"),
                    Some("studio")
                );
            })
        });
        cx.run_until_parked();
    };
    let on_agent = |cx: &mut TestAppContext, how: &str| {
        ui.wait_for_project(cx, "agent-scratch");
        assert_eq!(ui.chip(cx).as_deref(), Some("agent"), "{how}");
    };

    open_thread(cx);
    // What the next start knows of studio before it answers.
    let saved = cx
        .read(|cx| ui.app.read(cx).linked_snapshot_for_test("studio"))
        .and_then(|bytes| conn_state::environments::LinkedShellSnapshot::from_json(&bytes))
        .expect("a saved shell");
    assert_eq!(
        saved.scratch_workspace_root.as_deref(),
        Some("/scratch/studio")
    );
    ui.click(cx, "New thread in No project");
    on_agent(cx, "New thread in the header");

    open_thread(cx);
    cx.update(|cx| {
        ui.app.update(cx, |app, cx| {
            app.settle_thread("thread-selected".to_owned(), true, cx)
        })
    });
    on_agent(cx, "settling the last thread");

    open_thread(cx);
    cx.update(|cx| {
        ui.app.update(cx, |app, cx| {
            app.delete_thread_for_test("thread-selected", cx)
        })
    });
    on_agent(cx, "deleting the last thread");

    // Listed again after its link was off, the shell is still saved with its General folder,
    // which studio's config named before.
    cx.update(|cx| {
        ui.app.update(cx, |app, cx| {
            app.set_linked_environment_enabled("studio", false, cx);
            app.set_linked_environment_enabled("studio", true, cx);
            app.add_linked_shell_for_test("studio", "studio", general_on_studio(), cx);
        })
    });
    let saved = cx
        .read(|cx| ui.app.read(cx).linked_snapshot_for_test("studio"))
        .and_then(|bytes| conn_state::environments::LinkedShellSnapshot::from_json(&bytes))
        .expect("a saved shell");
    assert_eq!(
        saved.scratch_workspace_root.as_deref(),
        Some("/scratch/studio")
    );
}

/// An agent Node nobody can reach: New thread still opens on it, Send says so by name and
/// launches nowhere, and the picker moves the same draft to a machine that is there.
#[gpui_kit::test]
fn new_thread_never_leaves_an_unreachable_agent_node_by_itself(cx: &mut TestAppContext) {
    let (nick, agent) = (Machine::start("nick"), Machine::start("agent"));
    agent.down.send_replace(true);
    let nodes = [("nick", &nick, false), ("agent", &agent, true)];
    let ui = FleetApp::mount(cx, &nodes, &[]);
    cx.update(|cx| {
        ui.app.update(cx, |app, cx| {
            app.connect_linked_for_test("agent", agent.config(), cx)
        })
    });
    ui.start_new_thread(cx);
    let draft = ui.draft_id(cx);
    ui.type_text(cx, "Do not lose this");
    ui.wait(cx, "the offline agent", |app, cx| {
        let chat = app.chat_for_test();
        chat.read(cx)
            .error_for_test()
            .is_some_and(|error| error.contains("agent is offline"))
    });
    ui.send(cx);
    ui.assert_refused(cx, "agent", &draft, "Do not lose this");
    assert!(nick.launches().is_empty());
    assert_eq!(nick.saw("projects.ensureScratch"), 0);

    ui.pick(cx, "nick");
    ui.wait_for_project(cx, "nick-scratch");
    assert_eq!(ui.error(cx), None);
    ui.send(cx);
    ui.wait(cx, "the thread", |app, _| {
        app.selected_thread_for_test() == Some("nick-thread")
    });
    assert_eq!(nick.launches().len(), 1);
    assert_eq!(
        nick.launches()[0]["initialMessage"]["text"],
        "Do not lose this"
    );
    assert_eq!(nick.launches()[0]["modelSelection"]["model"], "nick-model");
    assert!(agent.launches().is_empty());
}

/// The machine goes away between the pick and Send, then leaves the fleet: each time Send names
/// it, keeps the draft there and launches nowhere, until another machine is picked.
#[gpui_kit::test]
fn new_thread_refuses_a_machine_that_left_before_send(cx: &mut TestAppContext) {
    let (nick, agent, studio) = (
        Machine::start("nick"),
        Machine::start("agent"),
        Machine::start("studio"),
    );
    let ui = FleetApp::mount(
        cx,
        &[
            ("nick", &nick, false),
            ("agent", &agent, true),
            ("studio", &studio, false),
        ],
        &["agent", "studio"],
    );
    ui.new_thread(cx);
    ui.pick(cx, "studio");
    ui.wait_for_project(cx, "studio-scratch");
    let draft = ui.draft_id(cx);
    ui.type_text(cx, "Keep me");

    studio.down.send_replace(true);
    ui.wait(cx, "the disconnect", |app, _| {
        !app.linked_connected_for_test("studio")
    });
    ui.send(cx);
    ui.assert_refused(cx, "studio", &draft, "Keep me");
    assert_eq!(ui.chip(cx).as_deref(), Some("studio, offline"));

    studio.down.send_replace(false);
    ui.wait(cx, "the reconnect", |app, _| {
        app.linked_connected_for_test("studio")
    });
    assert_eq!(ui.error(cx), None, "the error goes with the outage");

    // Orbit takes the machine out of the fleet; its connection may still stand.
    let left = [("nick", &nick, false), ("agent", &agent, true)];
    cx.update(|cx| {
        ui.app
            .update(cx, |app, _| app.set_fleet_for_test(fleet_of(&left)))
    });
    ui.send(cx);
    ui.assert_refused(cx, "studio", &draft, "Keep me");
    for machine in [&nick, &agent, &studio] {
        assert!(machine.launches().is_empty(), "{}", machine.name);
    }

    ui.pick(cx, "agent");
    ui.wait_for_project(cx, "agent-scratch");
    ui.send(cx);
    ui.wait(cx, "the thread", |app, _| {
        app.selected_thread_for_test() == Some("agent-thread")
    });
    assert_eq!(agent.launches().len(), 1);
    assert_eq!(agent.launches()[0]["initialMessage"]["text"], "Keep me");
    assert!(nick.launches().is_empty() && studio.launches().is_empty());
}

/// A machine whose link the user turned off can't be picked, and a draft already on it opens no
/// connection and launches nowhere.
#[gpui_kit::test]
fn new_thread_respects_a_turned_off_link(cx: &mut TestAppContext) {
    let (nick, agent, studio) = (
        Machine::start("nick"),
        Machine::start("agent"),
        Machine::start("studio"),
    );
    let hub = SessionHub::session("srv-off", &studio);
    let ui = FleetApp::mount(
        cx,
        &[
            ("nick", &nick, false),
            ("agent", &agent, true),
            ("srv-off", &studio, false),
        ],
        &["agent", "srv-off"],
    );
    ui.new_thread(cx);
    ui.pick(cx, "studio");
    ui.wait_for_project(cx, "studio-scratch");
    let draft = ui.draft_id(cx);
    ui.type_text(cx, "Not there");
    cx.update(|cx| {
        ui.app.update(cx, |app, cx| {
            app.set_linked_environment_enabled("srv-off", false, cx)
        })
    });
    ui.send(cx);
    ui.assert_refused(cx, "studio", &draft, "Not there");
    assert!(
        ui.error(cx)
            .is_some_and(|error| error.contains("turned off")),
    );

    ui.pick(cx, "agent");
    ui.wait_for_project(cx, "agent-scratch");
    ui.pick(cx, "studio, turned off");
    let_answers_land(cx);
    assert!(
        ui.chip(cx).is_some_and(|chip| chip == "agent"),
        "the row does nothing"
    );
    hub.uninstall();
    assert_eq!(hub.reads(), 0, "no session was asked for");
    assert!(!cx.read(|cx| ui.app.read(cx).linked_connected_for_test("srv-off")));
    for machine in [&nick, &agent, &studio] {
        assert!(machine.launches().is_empty(), "{}", machine.name);
    }
}

/// What the Hub or a server answers can quote a credential: the error names the machine and
/// never shows it.
#[gpui_kit::test]
fn new_thread_machine_errors_never_show_credentials(cx: &mut TestAppContext) {
    const CANARY: &str = "synthetic-canary-credential";
    let (nick, agent, studio) = (
        Machine::start("nick"),
        Machine::start("agent"),
        Machine::start("studio"),
    );
    let hub = SessionHub::install(
        "srv-refused",
        403,
        json!({"error": {"code": "auth.forbidden", "message": format!("Bearer {CANARY}")}}),
    );
    let ui = FleetApp::mount(
        cx,
        &[
            ("nick", &nick, false),
            ("agent", &agent, true),
            ("srv-refused", &studio, false),
        ],
        &["agent"],
    );
    ui.new_thread(cx);
    let draft = ui.draft_id(cx);
    ui.type_text(cx, "Say it plainly");
    ui.pick(cx, "studio, not connected");
    ui.wait(cx, "the failed pairing", |app, cx| {
        let chat = app.chat_for_test();
        chat.read(cx).error_for_test().is_some()
    });
    ui.assert_refused(cx, "studio", &draft, "Say it plainly");
    assert!(!ui.error(cx).is_some_and(|error| error.contains(CANARY)));
    hub.uninstall();
    ui.send(cx);
    ui.assert_refused(cx, "studio", &draft, "Say it plainly");
    assert!(!ui.error(cx).is_some_and(|error| error.contains(CANARY)));

    ui.pick(cx, "agent");
    ui.wait_for_project(cx, "agent-scratch");
    *agent.refuse_launch.lock().expect("refusal") =
        Some(format!("upstream said 401 for Bearer {CANARY}"));
    ui.send(cx);
    ui.wait(cx, "the refused launch", |app, cx| {
        let chat = app.chat_for_test();
        chat.read(cx).error_for_test().is_some()
    });
    ui.assert_refused(cx, "agent", &draft, "Say it plainly");
    let error = ui.error(cx).expect("an error");
    assert!(error.contains("upstream said 401"), "{error}");
    assert!(!error.contains(CANARY), "{error}");
    assert!(nick.launches().is_empty() && studio.launches().is_empty());
}

/// New thread before Orbit listed the fleet: nothing launches on the primary connection in the
/// meantime, and the draft moves to the agent once Orbit names it.
#[gpui_kit::test]
fn new_thread_opened_before_orbit_answers_moves_to_the_agent(cx: &mut TestAppContext) {
    let (nick, agent) = (Machine::start("nick"), Machine::start("agent"));
    let nodes = [("nick", &nick, false), ("agent", &agent, true)];
    let ui = FleetApp::mount(cx, &nodes, &["agent"]);
    cx.update(|cx| {
        ui.app.update(cx, |app, cx| {
            app.set_fleet_for_test(conn_desktop::orbit::OrbitFleet::default());
            app.await_fleet_for_test(None, cx);
        })
    });
    ui.start_new_thread(cx);
    ui.wait_for_project(cx, "nick-scratch");
    let draft = ui.draft_id(cx);
    ui.type_text(cx, "Early bird");
    ui.send(cx);
    assert!(ui.error(cx).is_some_and(|error| error.contains("Orbit")));
    assert_eq!(ui.text(cx), "Early bird");
    assert!(nick.launches().is_empty());

    cx.update(|cx| {
        ui.app.update(cx, |app, cx| {
            app.await_fleet_for_test(Some(fleet_of(&nodes)), cx)
        })
    });
    ui.wait_for_project(cx, "agent-scratch");
    assert_eq!(ui.draft_id(cx), draft);
    assert_eq!(ui.text(cx), "Early bird");
    ui.send(cx);
    ui.wait(cx, "the thread", |app, _| {
        app.selected_thread_for_test() == Some("agent-thread")
    });
    assert!(nick.launches().is_empty());
}

/// The profile read Settings › Sync now makes on a Hub whose registries do not answer.
fn read_with_registries_down(node: &str) -> crate::orbit_sync::OrbitFetchResult {
    let hub = std::sync::Arc::new(SessionHub {
        environment: String::new(),
        answer: (
            503,
            json!({"error": {"code": "unavailable", "message": "down"}}),
        ),
        reads: std::sync::atomic::AtomicUsize::new(0),
    });
    let node = fleet_read(node, conn_desktop::orbit::OrbitFleet::default()).node;
    RT.block_on(crate::orbit_sync::read_after_me(
        hub,
        node,
        0,
        None,
        crate::orbit_sync::ProfileTrigger::Settings,
    ))
    .expect("the profile read itself succeeds")
}

/// A profile read that listed `fleet`.
fn fleet_read(
    node: &str,
    fleet: conn_desktop::orbit::OrbitFleet,
) -> crate::orbit_sync::OrbitFetchResult {
    let mut read = crate::app::late_connect_cache_tests::orbit_fetch(Vec::new(), node);
    read.fleet = Some(fleet);
    read
}

/// A fleet read that failed says nothing of the agent: the known one stays, and General never
/// turns to the primary connection. A read that did list no agent keeps General there.
#[gpui_kit::test]
fn new_thread_keeps_the_agent_through_a_failed_fleet_read(cx: &mut TestAppContext) {
    let (nick, agent) = (Machine::start("nick"), Machine::start("agent"));
    let nodes = [("nick", &nick, false), ("agent", &agent, true)];
    let ui = FleetApp::mount(cx, &nodes, &["agent"]);
    let finish = |cx: &mut TestAppContext, read| {
        cx.update(|cx| {
            ui.app
                .update(cx, |app, cx| app.finish_profile_read_for_test(Ok(read), cx))
        });
    };
    finish(cx, fleet_read("nick", fleet_of(&nodes)));
    finish(cx, read_with_registries_down("nick"));

    ui.new_thread(cx);
    assert_eq!(ui.chip(cx).as_deref(), Some("agent"));
    ui.type_text(cx, "Still the agent");
    ui.send(cx);
    ui.wait(cx, "the thread", |app, _| {
        app.selected_thread_for_test() == Some("agent-thread")
    });
    assert_eq!(agent.launches().len(), 1);
    assert!(nick.launches().is_empty());

    finish(cx, fleet_read("nick", fleet_of(&nodes[..1])));
    ui.start_new_thread(cx);
    ui.wait_for_project(cx, "nick-scratch");
    assert_eq!(ui.chip(cx), None, "no agent, nothing to choose");
    ui.type_text(cx, "No agent here");
    ui.send(cx);
    ui.wait(cx, "the thread", |app, _| {
        app.selected_thread_for_test() == Some("nick-thread")
    });
    assert_eq!(nick.launches().len(), 1);
}

/// The first reads after a start fail, the registries alone or the whole profile: nothing is
/// known of an agent, so Send waits for Orbit, until the user picks the primary connection.
#[gpui_kit::test]
fn new_thread_waits_for_orbit_after_failed_first_reads(cx: &mut TestAppContext) {
    let (nick, agent) = (Machine::start("nick"), Machine::start("agent"));
    let ui = FleetApp::mount(
        cx,
        &[("nick", &nick, false), ("agent", &agent, true)],
        &["agent"],
    );
    cx.update(|cx| {
        ui.app
            .update(cx, |app, cx| app.await_fleet_for_test(None, cx))
    });
    ui.start_new_thread(cx);
    ui.wait_for_project(cx, "nick-scratch");
    let draft = ui.draft_id(cx);
    ui.type_text(cx, "Not on nick");
    let unreachable = conn_desktop::orbit::ProfileError::Unreachable("down".to_owned());
    for outcome in [Ok(read_with_registries_down("nick")), Err(unreachable)] {
        cx.update(|cx| {
            ui.app.update(cx, |app, cx| {
                app.finish_profile_read_for_test(outcome, cx);
                // The test build runs with Orbit off, which another Hub identity would restore.
                app.await_fleet_for_test(None, cx);
            })
        });
        assert_eq!(ui.chip(cx).as_deref(), Some("Waiting for Orbit"));
        ui.send(cx);
        assert!(ui.error(cx).is_some_and(|error| error.contains("Orbit")));
        assert_eq!(ui.draft_id(cx), draft);
        assert_eq!(ui.text(cx), "Not on nick");
    }
    let_answers_land(cx);
    assert!(nick.launches().is_empty() && agent.launches().is_empty());

    ui.pick(cx, "nick");
    ui.wait_for_project(cx, "nick-scratch");
    assert_eq!(ui.chip(cx).as_deref(), Some("nick"));
    ui.send(cx);
    ui.wait(cx, "the thread", |app, _| {
        app.selected_thread_for_test() == Some("nick-thread")
    });
    assert_eq!(nick.launches().len(), 1);
}

/// The fleet's only Node is the agent and the primary connection. Orbit removes it while its
/// socket stays open: the draft on it launches nothing, and moves on once Orbit lists another.
#[gpui_kit::test]
fn new_thread_refuses_the_last_machine_orbit_removed(cx: &mut TestAppContext) {
    let (agent, studio) = (Machine::start("agent"), Machine::start("studio"));
    let ui = FleetApp::mount(cx, &[("agent", &agent, true)], &[]);
    ui.new_thread(cx);
    let draft = ui.draft_id(cx);
    ui.type_text(cx, "Keep this one");
    let list = |cx: &mut TestAppContext, fleet| {
        cx.update(|cx| {
            ui.app
                .update(cx, |app, cx| app.await_fleet_for_test(Some(fleet), cx))
        });
    };
    list(cx, conn_desktop::orbit::OrbitFleet::default());
    assert!(cx.read(|cx| ui.app.read(cx).primary_connected_for_test()));
    ui.send(cx);
    ui.assert_refused(cx, "agent", &draft, "Keep this one");
    assert_eq!(ui.chip(cx).as_deref(), Some("agent, unavailable"));
    let_answers_land(cx);
    assert!(agent.launches().is_empty());

    cx.update(|cx| {
        ui.app.update(cx, |app, cx| {
            app.connect_linked_for_test("studio", studio.config(), cx)
        })
    });
    list(cx, fleet_of(&[("studio", &studio, false)]));
    ui.wait(cx, "studio", |app, _| {
        app.linked_connected_for_test("studio")
    });
    ui.pick(cx, "studio");
    ui.wait_for_project(cx, "studio-scratch");
    ui.send(cx);
    ui.wait(cx, "the thread", |app, _| {
        app.selected_thread_for_test() == Some("studio-thread")
    });
    assert_eq!(
        studio.launches()[0]["initialMessage"]["text"],
        "Keep this one"
    );
    assert!(agent.launches().is_empty());
}

/// How a saved shell lists the project of its one thread.
#[derive(Clone, Copy)]
struct SavedProject {
    title: &'static str,
    folder: &'static str,
    icon: Option<&'static str>,
    repository: bool,
    /// The General folder saved with the shell; none in a file of an older version.
    scratch_root: Option<&'static str>,
}

const PLAIN: SavedProject = SavedProject {
    title: "Odds and ends",
    folder: "/srv/studio",
    icon: None,
    repository: false,
    scratch_root: None,
};

/// Lists studio from a saved shell only, as a start does before studio answers, and opens its
/// one thread.
fn open_saved_thread(ui: &FleetApp, cx: &mut TestAppContext, project: SavedProject) {
    let mut shell = kitchen_sink_shell();
    let mut row = conn_contract::to_json(&shell.projects[0]);
    row["id"] = json!("studio-project");
    row["title"] = json!(project.title);
    row["workspaceRoot"] = json!(project.folder);
    if let Some(icon) = project.icon {
        row["projectIcon"] = json!({"kind": "lucide", "name": icon, "color": "gray"});
    }
    if project.repository {
        row["repositoryIdentity"] = json!({
            "canonicalKey": "github.com/acme/studio",
            "locator": {
                "source": "git-remote",
                "remoteName": "origin",
                "remoteUrl": "https://github.com/acme/studio.git",
            },
        });
    }
    shell.projects = vec![conn_contract::from_json(row).expect("a project row")];
    shell.threads.retain(|t| t.id == "thread-selected");
    shell.threads[0].project_id = "studio-project".to_owned();
    let mut saved =
        conn_state::environments::LinkedShellSnapshot::capture("studio", "studio", &shell);
    saved.scratch_workspace_root = project.scratch_root.map(str::to_owned);
    let bytes = saved.to_json().expect("serializes");
    cx.update(|cx| {
        ui.app.update(cx, |app, cx| {
            app.set_linked_environment_enabled("studio", false, cx);
            app.set_linked_environment_enabled("studio", true, cx);
            app.set_shell(conn_state::ShellState::default(), cx);
            app.restore_linked_snapshot_for_test(&bytes, cx);
            app.select_thread("thread-selected", cx);
            assert_eq!(
                app.linked_environment_of_thread("thread-selected"),
                Some("studio")
            );
        })
    });
    cx.run_until_parked();
}

/// A start lists studio's saved threads while studio is away, so its config is not known. A
/// General thread there leads New thread to the agent, told by the saved scratch folder or, in a
/// file of an older version, by any mark the server gave General, also after a rename. A
/// project's thread leads to its project. The same holds after the last such thread is deleted.
#[gpui_kit::test]
fn new_thread_from_a_cached_general_thread_starts_on_the_agent(cx: &mut TestAppContext) {
    let (nick, agent, studio) = (
        Machine::start("nick"),
        Machine::start("agent"),
        Machine::start("studio"),
    );
    let ui = FleetApp::mount(
        cx,
        &[
            ("nick", &nick, false),
            ("agent", &agent, true),
            ("studio", &studio, false),
        ],
        &["agent"],
    );
    let general = [
        SavedProject {
            scratch_root: Some("/srv/studio"),
            ..PLAIN
        },
        SavedProject {
            title: "No project",
            ..PLAIN
        },
        // Renamed, with the icon the server gave it, or in the server's default folder.
        SavedProject {
            icon: Some("message-square-dashed"),
            ..PLAIN
        },
        SavedProject {
            folder: "/Users/studio/.conn/scratch",
            ..PLAIN
        },
    ];
    let projects = [
        PLAIN,
        SavedProject {
            title: "No project",
            scratch_root: Some("/scratch/other"),
            ..PLAIN
        },
        SavedProject {
            folder: "/Users/studio/code/scratch",
            repository: true,
            ..PLAIN
        },
    ];
    for (saved, is_general) in general
        .into_iter()
        .map(|saved| (saved, true))
        .chain(projects.into_iter().map(|saved| (saved, false)))
    {
        for from_header in [true, false] {
            open_saved_thread(&ui, cx, saved);
            if from_header {
                ui.click(cx, &format!("New thread in {}", saved.title));
            } else {
                cx.update(|cx| {
                    ui.app.update(cx, |app, cx| {
                        app.delete_thread_for_test("thread-selected", cx)
                    })
                });
            }
            let (project, chip) = if is_general {
                ("agent-scratch", "agent")
            } else {
                ("studio-project", "studio, not connected")
            };
            ui.wait_for_project(cx, project);
            assert_eq!(
                ui.chip(cx).as_deref(),
                Some(chip),
                "{} in {}, header {from_header}",
                saved.title,
                saved.folder
            );
        }
    }
    assert_eq!(studio.saw("projects.ensureScratch"), 0);
}

/// The whole way of a restart: studio's server named its General project while it was connected,
/// and that is saved with its shell. After the start studio is away, its config never comes and
/// nothing asks it for General, yet its General thread leads New thread to the agent. The project
/// has a new name and is not in the configured folder: only its saved identity tells it. The
/// project beside it, which even has General's old name, stays a project.
#[gpui_kit::test]
fn new_thread_from_a_saved_general_thread_needs_no_config(cx: &mut TestAppContext) {
    let (nick, agent, studio) = (
        Machine::start("nick"),
        Machine::start("agent"),
        Machine::start("studio"),
    );
    let nodes = [
        ("nick", &nick, false),
        ("agent", &agent, true),
        ("studio", &studio, false),
    ];
    let mut shell = kitchen_sink_shell();
    let row = |id: &str, title: &str, folder: &str| {
        let mut row = conn_contract::to_json(&kitchen_sink_shell().projects[0]);
        row["id"] = json!(id);
        row["title"] = json!(title);
        row["workspaceRoot"] = json!(folder);
        conn_contract::from_json(row).expect("a project row")
    };
    shell.projects = vec![
        row("studio-scratch", "Odds and ends", "/srv/odds"),
        row("studio-app", "No project", "/srv/app"),
    ];
    shell
        .threads
        .retain(|t| ["thread-selected", "thread-pinned"].contains(&t.id.as_str()));
    for thread in &mut shell.threads {
        thread.project_id = match thread.id.as_str() {
            "thread-selected" => "studio-scratch".to_owned(),
            _ => "studio-app".to_owned(),
        };
    }

    // The last session: a General draft on studio made its server name the project.
    let before = FleetApp::mount(cx, &nodes, &["agent", "studio"]);
    before.new_thread(cx);
    before.pick(cx, "studio");
    before.wait_for_project(cx, "studio-scratch");
    let saved = cx.update(|cx| {
        before.app.update(cx, |app, cx| {
            app.add_linked_shell_for_test("studio", "studio", shell, cx);
            app.linked_snapshot_for_test("studio")
                .expect("a saved shell")
        })
    });
    let saved = conn_state::environments::LinkedShellSnapshot::from_json(&saved)
        .expect("a readable snapshot");
    assert_eq!(saved.scratch_project_id.as_deref(), Some("studio-scratch"));
    let (asked, configs) = (
        studio.saw("projects.ensureScratch"),
        studio.saw("subscribeServerConfig"),
    );

    // The next one: only the agent answers.
    let after = FleetApp::mount(cx, &nodes, &["agent"]);
    for (thread, project, title) in [
        ("thread-selected", "agent-scratch", "Odds and ends"),
        ("thread-pinned", "studio-app", "No project"),
    ] {
        for from_header in [true, false] {
            let mut saved = saved.clone();
            // The last thread there, so that leaving it plans a new one.
            saved.threads.retain(|t| t.id == thread);
            let bytes = saved.to_json().expect("serializes");
            cx.update(|cx| {
                after.app.update(cx, |app, cx| {
                    app.set_linked_environment_enabled("studio", false, cx);
                    app.set_linked_environment_enabled("studio", true, cx);
                    app.set_shell(conn_state::ShellState::default(), cx);
                    app.restore_linked_snapshot_for_test(&bytes, cx);
                    app.select_thread(thread, cx);
                    assert_eq!(app.linked_environment_of_thread(thread), Some("studio"));
                    assert!(app.environment_catalog(Some("studio")).is_none());
                })
            });
            cx.run_until_parked();
            if from_header {
                after.click(cx, &format!("New thread in {title}"));
            } else {
                cx.update(|cx| {
                    after
                        .app
                        .update(cx, |app, cx| app.delete_thread_for_test(thread, cx))
                });
            }
            after.wait_for_project(cx, project);
            let chip = after.chip(cx).expect("the machine chip");
            assert_eq!(
                chip.starts_with("agent"),
                project == "agent-scratch",
                "{thread}, header {from_header}: {chip}"
            );
        }
    }
    assert_eq!(studio.saw("projects.ensureScratch"), asked);
    assert_eq!(studio.saw("subscribeServerConfig"), configs);
}

/// An older file whose project bears no mark at all: its draft can't launch before studio says
/// which project is General. If it is this one, the draft goes to the agent with its text;
/// otherwise it stays in its project and launches there.
#[gpui_kit::test]
fn new_thread_beside_an_unproven_project_settles_once_its_machine_answers(cx: &mut TestAppContext) {
    for (folder, is_general) in [("/scratch/studio", true), ("/srv/studio", false)] {
        let (nick, agent, studio) = (
            Machine::start("nick"),
            Machine::start("agent"),
            Machine::start("studio"),
        );
        let ui = FleetApp::mount(
            cx,
            &[
                ("nick", &nick, false),
                ("agent", &agent, true),
                ("studio", &studio, false),
            ],
            &["agent"],
        );
        open_saved_thread(&ui, cx, SavedProject { folder, ..PLAIN });
        ui.click(cx, "New thread in Odds and ends");
        let draft = ui.draft_id(cx);
        ui.type_text(cx, "Wait for studio");
        ui.send(cx);
        ui.assert_refused(cx, "studio", &draft, "Wait for studio");

        // Studio answers. Its config names `/scratch/studio` as General's folder.
        cx.update(|cx| {
            ui.app.update(cx, |app, cx| {
                app.connect_linked_for_test("studio", studio.config(), cx)
            })
        });
        ui.wait(cx, "studio's config", |app, _| {
            app.linked_connected_for_test("studio")
                && app
                    .environment_catalog(Some("studio"))
                    .is_some_and(|catalog| catalog.default_model().is_some())
        });
        let (on, elsewhere, project) = if is_general {
            (&agent, &studio, "agent-scratch")
        } else {
            (&studio, &agent, "studio-project")
        };
        ui.wait_for_project(cx, project);
        assert_eq!(ui.chip(cx).as_deref(), Some(on.name));
        assert_eq!(ui.draft_id(cx), draft, "the same draft");
        assert_eq!(ui.text(cx), "Wait for studio");
        ui.send(cx);
        assert!(
            pump_until(cx, |_| on.launches().len() == 1),
            "launched on {}",
            on.name
        );
        assert_eq!(on.launches()[0]["projectId"], project);
        assert!(elsewhere.launches().is_empty() && nick.launches().is_empty());
    }
}

/// Turning off the link behind a project draft takes the project off the list, not the draft off
/// its machine: Send names the machine and reaches no server until the user picks another one.
#[gpui_kit::test]
fn new_thread_project_draft_stays_home_when_its_link_is_turned_off(cx: &mut TestAppContext) {
    let (nick, agent, studio) = (
        Machine::start("nick"),
        Machine::start("agent"),
        Machine::start("studio"),
    );
    let ui = FleetApp::mount(
        cx,
        &[
            ("nick", &nick, false),
            ("agent", &agent, true),
            ("srv-home", &studio, false),
        ],
        &["agent", "srv-home"],
    );
    let mut shell = kitchen_sink_shell();
    shell.projects[0].id = "proj-studio".to_owned();
    shell.projects[0].title = "studio-app".to_owned();
    shell.threads.clear();
    let draft = cx
        .update_window(ui.window, |_, window, cx| {
            ui.app.update(cx, |app, cx| {
                app.add_linked_shell_for_test("srv-home", "studio", shell, cx);
                let draft = app.open_project_draft("proj-studio".to_owned(), Some(window), cx);
                app.select_model("codex", "studio-pick", None, cx);
                draft
            })
        })
        .expect("test window");
    ui.type_text(cx, "For the studio app");
    assert_eq!(ui.chip(cx).as_deref(), Some("studio"));
    cx.update(|cx| {
        ui.app.update(cx, |app, cx| {
            app.set_linked_environment_enabled("srv-home", false, cx);
            assert_eq!(app.linked_environment_of_project("proj-studio"), None);
        })
    });
    ui.send(cx);
    ui.assert_refused(cx, "studio", &draft, "For the studio app");
    assert!(
        ui.error(cx)
            .is_some_and(|error| error.contains("turned off"))
    );
    assert_eq!(
        ui.draft(cx),
        Some((draft.clone(), "proj-studio".to_owned())),
        "its project stays"
    );
    let_answers_land(cx);
    for machine in [&nick, &agent, &studio] {
        assert!(machine.launches().is_empty(), "{}", machine.name);
    }

    ui.pick(cx, "agent");
    ui.wait_for_project(cx, "agent-scratch");
    assert_eq!(ui.draft_id(cx), draft);
    ui.send(cx);
    ui.wait(cx, "the thread", |app, _| {
        app.selected_thread_for_test() == Some("agent-thread")
    });
    let launches = agent.launches();
    assert_eq!(launches.len(), 1);
    assert_eq!(launches[0]["modelSelection"]["model"], "agent-model");
    assert!(nick.launches().is_empty() && studio.launches().is_empty());
}

const MARKED: &str = "Attachment not on this machine: remove and reattach";
const LOCKED: &str = "studio. Remove the attached files to switch machines";

/// Studio beside the agent, with an empty draft on studio.
fn mount_on_studio(
    cx: &mut TestAppContext,
    nick: &Machine,
    agent: &Machine,
    studio: &Machine,
) -> FleetApp {
    let ui = FleetApp::mount(
        cx,
        &[
            ("nick", nick, false),
            ("agent", agent, true),
            ("studio", studio, false),
        ],
        &["agent", "studio"],
    );
    ui.new_thread(cx);
    ui.pick(cx, "studio");
    ui.wait_for_project(cx, "studio-scratch");
    ui
}

/// A file locks the picker while it uploads, once it is up and after it failed; the chip says
/// what to do. Removing it unlocks the picker.
#[gpui_kit::test]
fn new_thread_machine_attachment_locks_the_picker_until_it_is_removed(cx: &mut TestAppContext) {
    let (nick, agent, studio) = (
        Machine::start("nick"),
        Machine::start("agent"),
        Machine::start("studio"),
    );
    let ui = mount_on_studio(cx, &nick, &agent, &studio);
    for (answer, state) in [
        (UploadAnswer::Hang, "uploading"),
        (UploadAnswer::Store, "ready:studio-file"),
        (UploadAnswer::Fail, "error:"),
    ] {
        *studio.uploads.lock().expect("uploads") = answer;
        // The menu closes when a file lands while it is open.
        ui.click(cx, "Machine: studio");
        ui.attach(cx, "notes.txt");
        ui.wait_for_file(cx, state);
        assert_eq!(ui.labels(cx), [format!("Machine: {LOCKED}")], "{state}");
        ui.click(cx, &format!("Machine: {LOCKED}"));
        assert_eq!(ui.labels(cx).len(), 1, "{state}: the menu stays closed");
        cx.update(|cx| {
            ui.app
                .update(cx, |app, cx| app.select_draft_machine("agent", cx))
        });
        assert_eq!(ui.chip(cx).as_deref(), Some(LOCKED), "{state}");

        ui.click(cx, "Remove attachment");
        assert_eq!(ui.files(cx), Vec::<String>::new());
        assert_eq!(ui.chip(cx).as_deref(), Some("studio"), "{state}: unlocked");
    }
    ui.pick(cx, "agent");
    ui.wait_for_project(cx, "agent-scratch");
}

/// A file attached after the pick goes up to that machine only, and the launch there carries its
/// id.
#[gpui_kit::test]
fn new_thread_machine_attachment_uploads_and_launches_on_the_picked_machine(
    cx: &mut TestAppContext,
) {
    let (nick, agent, studio) = (
        Machine::start("nick"),
        Machine::start("agent"),
        Machine::start("studio"),
    );
    let ui = mount_on_studio(cx, &nick, &agent, &studio);
    ui.type_text(cx, "Read this");
    ui.attach(cx, "notes.txt");
    ui.wait_for_file(cx, "ready:studio-file");

    // A launch the machine refuses gives the file back with the text.
    *studio.refuse_launch.lock().expect("refusal") = Some("busy".to_owned());
    ui.send(cx);
    ui.wait(cx, "the refused launch", |app, cx| {
        let chat = app.chat_for_test();
        chat.read(cx).error_for_test().is_some()
    });
    assert_eq!(ui.text(cx), "Read this");
    assert_eq!(ui.files(cx), ["ready:studio-file"]);
    *studio.refuse_launch.lock().expect("refusal") = None;

    ui.send(cx);
    ui.wait(cx, "the thread", |app, _| {
        app.selected_thread_for_test() == Some("studio-thread")
    });
    let launches = studio.launches();
    let files = launches[1]["initialMessage"]["attachments"]
        .as_array()
        .expect("attachments");
    assert_eq!(files.len(), 1);
    assert_eq!(files[0]["id"], "studio-file");
    for machine in [&nick, &agent] {
        assert_eq!(machine.saw("attachments.createUploadUrl"), 0);
        assert!(machine.launches().is_empty(), "{}", machine.name);
    }
}

/// A stash carries its files' machine. Restored on another machine they are marked, hold the
/// launch and lock the picker until they are removed; stashed again and restored on their own
/// machine they are good.
#[gpui_kit::test]
fn new_thread_machine_attachment_from_a_stash_never_launches_elsewhere(cx: &mut TestAppContext) {
    let (nick, agent, studio) = (
        Machine::start("nick"),
        Machine::start("agent"),
        Machine::start("studio"),
    );
    let ui = mount_on_studio(cx, &nick, &agent, &studio);
    ui.type_text(cx, "With a file");
    ui.attach(cx, "notes.txt");
    ui.wait_for_file(cx, "ready:studio-file");
    let marked = |cx: &mut TestAppContext| {
        cx.update_window(ui.window, |_, window, cx| has_label(window, cx, MARKED))
            .expect("test window")
    };
    let restore = |cx: &mut TestAppContext| {
        ui.press(cx, "cmd-s");
        ui.press(cx, "enter");
        assert_eq!(ui.text(cx), "With a file");
        assert_eq!(ui.files(cx), ["ready:studio-file"]);
    };
    ui.press(cx, "cmd-s");
    assert_eq!((ui.text(cx).as_str(), ui.files(cx).len()), ("", 0));

    ui.pick(cx, "agent");
    ui.wait_for_project(cx, "agent-scratch");
    restore(cx);
    assert!(marked(cx));
    assert!(
        ui.chip(cx)
            .is_some_and(|chip| chip.starts_with("agent. Remove"))
    );
    ui.send(cx);
    let_answers_land(cx);
    assert_eq!(ui.text(cx), "With a file", "nothing was sent");
    for machine in [&nick, &agent, &studio] {
        assert!(machine.launches().is_empty(), "{}", machine.name);
    }

    // Back on its own machine the file is sendable again.
    ui.press(cx, "cmd-s");
    ui.pick(cx, "studio");
    ui.wait_for_project(cx, "studio-scratch");
    restore(cx);
    assert!(!marked(cx));

    // On the agent once more: without the file, the text goes.
    ui.press(cx, "cmd-s");
    ui.pick(cx, "agent");
    ui.wait_for_project(cx, "agent-scratch");
    restore(cx);
    ui.click(cx, "Remove attachment");
    ui.send(cx);
    ui.wait(cx, "the thread", |app, _| {
        app.selected_thread_for_test() == Some("agent-thread")
    });
    let launches = agent.launches();
    assert_eq!(launches.len(), 1);
    assert_eq!(launches[0]["initialMessage"]["text"], "With a file");
    assert!(!launches[0].to_string().contains("studio-file"));
    assert!(studio.launches().is_empty());
}

/// A draft saved before Conn kept which server holds a file: the file is marked, wherever it
/// shows, and its id never goes out, also through the stash onto another machine.
#[gpui_kit::test]
fn new_thread_machine_attachment_of_an_older_draft_is_never_sent(cx: &mut TestAppContext) {
    let (nick, agent) = (Machine::start("nick"), Machine::start("agent"));
    let ui = FleetApp::mount(
        cx,
        &[("nick", &nick, false), ("agent", &agent, true)],
        &["agent"],
    );
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("drafts.json");
    // The file exactly as the version before this one wrote it.
    let older = json!({
        "version": 1,
        "drafts": [{
            "session": {
                "draft_id": "gpui-draft-older",
                "environment_id": "nick",
                "project_id": "proj-other",
                "created_at_ms": 1,
                "model_instance_id": null,
                "model_slug": null,
                "model_options": null,
                "runtime_mode": "full-access",
                "interaction_mode": "default",
                "use_worktree": false,
                "branch": null,
                "worktree_path": null,
                "start_from_origin": false,
            },
            "content": {
                "text": "An older note",
                "attachments": [{
                    "name": "notes.txt",
                    "size_bytes": 5,
                    "attachment": {
                        "type": "file",
                        "id": "nick-file",
                        "name": "notes.txt",
                        "mimeType": "text/plain",
                        "sizeBytes": 5,
                    },
                }],
            },
        }],
        "slots": [["nick:proj-other", "gpui-draft-older"]],
        "threads": [],
    });
    std::fs::write(&path, older.to_string()).expect("write drafts");
    cx.update_window(ui.window, |_, window, cx| {
        ui.app.update(cx, |app, cx| {
            app.set_drafts_path_for_test(path);
            app.restore_saved_drafts_for_test(cx);
            app.open_draft("gpui-draft-older", Some(window), cx);
        })
    })
    .expect("test window");
    let assert_held = |cx: &mut TestAppContext| {
        assert_eq!(ui.text(cx), "An older note");
        assert_eq!(ui.files(cx), ["ready:nick-file"]);
        ui.send(cx);
        let_answers_land(cx);
        assert_eq!(ui.text(cx), "An older note", "nothing was sent");
        let marked = cx
            .update_window(ui.window, |_, window, cx| has_label(window, cx, MARKED))
            .expect("test window");
        assert!(marked);
        assert!(nick.launches().is_empty() && agent.launches().is_empty());
    };
    assert_held(cx);
    ui.press(cx, "cmd-s");
    ui.pick(cx, "agent");
    ui.wait_for_project(cx, "agent-scratch");
    ui.press(cx, "cmd-s");
    ui.press(cx, "enter");
    assert_held(cx);

    ui.click(cx, "Remove attachment");
    ui.send(cx);
    ui.wait(cx, "the thread", |app, _| {
        app.selected_thread_for_test() == Some("agent-thread")
    });
    assert!(!agent.launches()[0].to_string().contains("nick-file"));
    assert!(nick.launches().is_empty());
}

/// A file attached while New thread waited for Orbit went to the primary connection. The draft
/// still moves to the agent Orbit names, with the file marked and nothing sent.
#[gpui_kit::test]
fn new_thread_machine_attachment_from_before_orbit_answered_is_marked(cx: &mut TestAppContext) {
    let (nick, agent) = (Machine::start("nick"), Machine::start("agent"));
    let nodes = [("nick", &nick, false), ("agent", &agent, true)];
    let ui = FleetApp::mount(cx, &nodes, &["agent"]);
    cx.update(|cx| {
        ui.app
            .update(cx, |app, cx| app.await_fleet_for_test(None, cx))
    });
    ui.start_new_thread(cx);
    ui.wait_for_project(cx, "nick-scratch");
    ui.type_text(cx, "With a file");
    ui.attach(cx, "notes.txt");
    ui.wait_for_file(cx, "ready:nick-file");
    cx.update(|cx| {
        ui.app.update(cx, |app, cx| {
            app.await_fleet_for_test(Some(fleet_of(&nodes)), cx)
        })
    });
    ui.wait_for_project(cx, "agent-scratch");
    ui.send(cx);
    let_answers_land(cx);
    assert!(
        cx.update_window(ui.window, |_, window, cx| has_label(window, cx, MARKED))
            .expect("test window")
    );
    assert_eq!(ui.text(cx), "With a file");
    assert!(nick.launches().is_empty() && agent.launches().is_empty());
}

#[gpui_kit::test]
fn composer_attach_file_uploads_via_background_tokio_runtime(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (window, app) = mount_app(cx);

    // Start a loopback mock WS + HTTP attachment server on `live::RT`.
    let addr = RT.block_on(async {
        let listener = match TcpListener::bind("127.0.0.1:0").await {
            Ok(l) => l,
            Err(err) => panic!("failed to bind loopback listener: {err}"),
        };
        let addr = match listener.local_addr() {
            Ok(a) => a,
            Err(err) => panic!("failed to read listener addr: {err}"),
        };
        tokio::spawn(async move {
            while let Ok((mut tcp, _)) = listener.accept().await {
                let mut peek = [0u8; 4096];
                let Ok(n) = tcp.peek(&mut peek).await else {
                    continue;
                };
                let head = String::from_utf8_lossy(&peek[..n]);
                if head.starts_with("POST /api/attachments/upload/") {
                    tokio::spawn(async move {
                        let mut raw = Vec::new();
                        let mut buf = [0u8; 4096];
                        let header_end = loop {
                            let Ok(read) = tcp.read(&mut buf).await else {
                                return;
                            };
                            if read == 0 {
                                return;
                            }
                            raw.extend_from_slice(&buf[..read]);
                            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                                break pos + 4;
                            }
                        };
                        let headers = String::from_utf8_lossy(&raw[..header_end]).into_owned();
                        let content_len = headers
                            .lines()
                            .find_map(|line| {
                                let (k, v) = line.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        while raw.len() < header_end + content_len {
                            let Ok(read) = tcp.read(&mut buf).await else {
                                break;
                            };
                            if read == 0 {
                                break;
                            }
                            raw.extend_from_slice(&buf[..read]);
                        }
                        let _ = tcp
                            .write_all(
                                b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}",
                            )
                            .await;
                    });
                    continue;
                }
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                        return;
                    };
                    while let Some(Ok(Message::Text(text))) = ws.next().await {
                        let Ok(frames) = conn_ws::decode_client_message(&text) else {
                            continue;
                        };
                        for frame in frames {
                            if let conn_ws::FromClient::Request(req) = frame
                                && req.tag == "attachments.createUploadUrl"
                            {
                                let reply = conn_ws::FromServer::Exit {
                                    request_id: req.id,
                                    exit: conn_ws::Exit::success(json!({
                                        "attachmentId": "att-gpui-test-1",
                                        "relativeUrl": "/api/attachments/upload/tok-gpui",
                                        "expiresAt": 1_900_000_000_000_i64
                                    })),
                                };
                                let _ = ws
                                    .send(Message::Text(
                                        conn_ws::encode_server_frame(&reply).into(),
                                    ))
                                    .await;
                            }
                        }
                    }
                });
            }
        });
        addr
    });

    let base_url = match url::Url::parse(&format!("http://{addr}")) {
        Ok(url) => url,
        Err(err) => panic!("invalid loopback URL: {err}"),
    };
    let (conn, mut events) = Connection::start(
        ServerConfig {
            http_base_url: base_url,
            credential: Credential::Bearer("test-token".to_owned()),
        },
        RT.handle(),
    );

    // Wait for the WebSocket client to reach Connected status.
    RT.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(ClientEvent::Status(ConnectionStatus::Connected))) =
                tokio::time::timeout(Duration::from_secs(1), events.recv()).await
            {
                return;
            }
        }
        panic!("mock connection did not reach Connected status");
    });

    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    let composer = cx.read(|cx| chat.read(cx).composer_for_test());
    cx.update(|cx| {
        chat.update(cx, |chat, cx| chat.set_connection(Some(conn), cx));
    });

    // Write a tiny PNG temp file and attach it from GPUI's main executor (no Tokio runtime entered).
    assert!(
        tokio::runtime::Handle::try_current().is_err(),
        "GPUI test thread must not have an entered Tokio runtime"
    );
    let tmp_png =
        std::env::temp_dir().join(format!("conn-gpui-test-attach-{}.png", std::process::id()));
    let png_bytes = [0x89_u8, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    if let Err(err) = std::fs::write(&tmp_png, png_bytes) {
        panic!("failed to write temp PNG: {err}");
    }

    let _ = cx.update_window(window, |_, window, cx| {
        app.update(cx, |app, cx| {
            app.attach_paths_to_composer(vec![tmp_png.clone()], window, cx);
        });
        window.render_frame(cx);
    });

    // Pump GPUI's async task queue until the background Tokio HTTP upload resolves back to Ready.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut ready = false;
    while std::time::Instant::now() < deadline {
        cx.run_until_parked();
        let states = cx.read(|cx| composer.read(cx).attachment_states_for_test());
        if states.iter().any(|(_, st)| st == "ready:att-gpui-test-1") {
            ready = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = std::fs::remove_file(&tmp_png);

    let final_states = cx.read(|cx| composer.read(cx).attachment_states_for_test());
    assert!(
        ready,
        "expected attached PNG to reach ready:att-gpui-test-1 on GPUI executor, got {final_states:?}"
    );
}

/// A loopback Conn server that hands out `attachment_id` and answers its first `fail_first`
/// uploads with a 500. Returns its address and how many uploads reached it.
pub(super) fn upload_mock_server(
    attachment_id: &'static str,
    fail_first: usize,
) -> (
    std::net::SocketAddr,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let uploads = std::sync::Arc::new(AtomicUsize::new(0));
    let counter = std::sync::Arc::clone(&uploads);
    let addr = RT.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback listener");
        let addr = listener.local_addr().expect("listener addr");
        tokio::spawn(async move {
            while let Ok((mut tcp, _)) = listener.accept().await {
                let mut peek = [0u8; 4096];
                let Ok(n) = tcp.peek(&mut peek).await else {
                    continue;
                };
                let head = String::from_utf8_lossy(&peek[..n]);
                if head.starts_with("POST /api/attachments/upload/") {
                    let seen = counter.fetch_add(1, Ordering::SeqCst);
                    tokio::spawn(async move {
                        let mut raw = Vec::new();
                        let mut buf = [0u8; 4096];
                        let header_end = loop {
                            let Ok(read) = tcp.read(&mut buf).await else {
                                return;
                            };
                            if read == 0 {
                                return;
                            }
                            raw.extend_from_slice(&buf[..read]);
                            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                                break pos + 4;
                            }
                        };
                        let headers = String::from_utf8_lossy(&raw[..header_end]).into_owned();
                        let content_len = headers
                            .lines()
                            .find_map(|line| {
                                let (k, v) = line.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        while raw.len() < header_end + content_len {
                            let Ok(read) = tcp.read(&mut buf).await else {
                                break;
                            };
                            if read == 0 {
                                break;
                            }
                            raw.extend_from_slice(&buf[..read]);
                        }
                        let reply: &[u8] = if seen < fail_first {
                            b"HTTP/1.1 500 Internal Server Error\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}"
                        } else {
                            b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}"
                        };
                        let _ = tcp.write_all(reply).await;
                    });
                    continue;
                }
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                        return;
                    };
                    while let Some(Ok(Message::Text(text))) = ws.next().await {
                        let Ok(frames) = conn_ws::decode_client_message(&text) else {
                            continue;
                        };
                        for frame in frames {
                            if let conn_ws::FromClient::Request(req) = frame
                                && req.tag == "attachments.createUploadUrl"
                            {
                                let reply = conn_ws::FromServer::Exit {
                                    request_id: req.id,
                                    exit: conn_ws::Exit::success(json!({
                                        "attachmentId": attachment_id,
                                        "relativeUrl": format!("/api/attachments/upload/tok-{attachment_id}"),
                                        "expiresAt": 1_900_000_000_000_i64
                                    })),
                                };
                                let _ = ws
                                    .send(Message::Text(
                                        conn_ws::encode_server_frame(&reply).into(),
                                    ))
                                    .await;
                            }
                        }
                    }
                });
            }
        });
        addr
    });
    (addr, uploads)
}

/// A connected client for a [`upload_mock_server`].
pub(super) fn connect_mock(addr: std::net::SocketAddr) -> Connection {
    let base_url = url::Url::parse(&format!("http://{addr}")).expect("loopback URL");
    let (conn, mut events) = Connection::start(
        ServerConfig {
            http_base_url: base_url,
            credential: Credential::Bearer("test-token".to_owned()),
        },
        RT.handle(),
    );
    RT.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(ClientEvent::Status(ConnectionStatus::Connected))) =
                tokio::time::timeout(Duration::from_secs(1), events.recv()).await
            {
                return;
            }
        }
        panic!("mock connection did not reach Connected status");
    });
    conn
}

/// Pumps GPUI until `done` holds, or five seconds pass.
pub(super) fn pump_until(
    cx: &mut TestAppContext,
    mut done: impl FnMut(&mut TestAppContext) -> bool,
) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        cx.run_until_parked();
        if done(cx) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

/// A draft's files upload only to its own thread's server. Moving the chat to a thread on
/// another linked environment must not re-upload a parked draft's failed file there: that id
/// is unknown to the draft's own server, which then refuses the send.
#[gpui_kit::test]
fn a_parked_draft_never_uploads_to_another_server(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (window, app) = mount_app(cx);
    let (addr_a, uploads_a) = upload_mock_server("att-on-a", 1);
    let (addr_b, uploads_b) = upload_mock_server("att-on-b", 0);
    let conn_a = connect_mock(addr_a);
    let conn_b = connect_mock(addr_b);
    let server_a = format!("http://{addr_a}/");
    let server_b = format!("http://{addr_b}/");

    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    let composer = cx.read(|cx| chat.read(cx).composer_for_test());
    // The threads themselves, so what draws them parks and shows their drafts as well.
    let show = |cx: &mut TestAppContext, server: &str, conn: &Connection, thread: &str| {
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                let mut state = chatty_thread();
                state.thread_id = thread.to_owned();
                app.set_thread_for_test(thread.to_owned(), state, cx);
            });
        });
        let _ = cx.update_window(window, |_, window, cx| {
            chat.update(cx, |chat, cx| {
                chat.set_environment_key(Some(server.to_owned()));
                chat.set_connection(Some(conn.clone()), cx);
            });
            let key = format!("thread:{thread}");
            composer.update(cx, |c, cx| {
                c.sync_draft_key(Some(&key), Some(&key), window, cx);
            });
        });
    };

    // A thread on A: the file's first upload fails there.
    show(cx, &server_a, &conn_a, "on-a");
    let tmp = std::env::temp_dir().join(format!("conn-gpui-parked-{}.txt", std::process::id()));
    std::fs::write(&tmp, b"hello").expect("write temp file");
    let _ = cx.update_window(window, |_, window, cx| {
        composer.update(cx, |c, cx| c.attach_paths(vec![tmp.clone()], window, cx));
    });
    let failed = pump_until(cx, |cx| {
        cx.read(|cx| composer.read(cx).attachment_states_for_test())
            .iter()
            .any(|(_, st)| st.starts_with("error:"))
    });
    let _ = std::fs::remove_file(&tmp);
    assert!(failed, "the first upload to A fails");

    // Open a thread on B: A's parked draft keeps its failed file and B gets nothing.
    show(cx, &server_b, &conn_b, "on-b");
    pump_until(cx, |_| false);
    assert_eq!(
        uploads_b.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "a draft of A must never upload to B"
    );
    let parked = cx.read(|cx| {
        composer
            .read(cx)
            .parked_attachment_states_for_test("thread:on-a")
    });
    assert_eq!(parked.len(), 1, "A's draft is parked: {parked:?}");
    assert!(
        parked.iter().all(|(_, st)| !st.starts_with("ready:")),
        "A's parked file holds no upload id from B: {parked:?}"
    );

    // Back on A, the file uploads again to A and gets A's id. The thread is narrower by then.
    resize_window(cx, window, 780.0);
    show(cx, &server_a, &conn_a, "on-a");
    let ready = pump_until(cx, |cx| {
        cx.read(|cx| composer.read(cx).attachment_states_for_test())
            .iter()
            .any(|(_, st)| st == "ready:att-on-a")
    });
    let states = cx.read(|cx| composer.read(cx).attachment_states_for_test());
    assert!(
        ready,
        "A's file uploads to A when its thread opens again: {states:?}"
    );
    assert_eq!(uploads_a.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(uploads_b.load(std::sync::atomic::Ordering::SeqCst), 0);

    // Leave for B with a second file of A still on its way, resize there, and come back: the
    // text and both files are A's, the file went up once, and nothing was sent on either side.
    let second = std::env::temp_dir().join(format!("conn-gpui-mid-{}.txt", std::process::id()));
    std::fs::write(&second, b"again").expect("write temp file");
    let _ = cx.update_window(window, |_, window, cx| {
        composer.update(cx, |c, cx| {
            c.set_text_for_test("with two files", window, cx);
            c.attach_paths(vec![second.clone()], window, cx);
        });
    });
    // The file is read, and its upload under way.
    assert!(pump_until(cx, |cx| {
        cx.read(|cx| composer.read(cx).attachment_states_for_test())
            .len()
            == 2
    }));
    show(cx, &server_b, &conn_b, "on-b");
    resize_window(cx, window, 900.0);
    let done = pump_until(cx, |cx| {
        cx.read(|cx| {
            composer
                .read(cx)
                .parked_attachment_states_for_test("thread:on-a")
        })
        .iter()
        .all(|(_, st)| st == "ready:att-on-a")
    });
    let _ = std::fs::remove_file(&second);
    assert!(done, "A's upload finishes while B shows");
    cx.read(|cx| {
        let shown = composer.read(cx);
        assert_eq!(shown.draft_text_for_test(cx), "", "B's own draft");
        assert!(shown.attachment_states_for_test().is_empty());
    });
    show(cx, &server_a, &conn_a, "on-a");
    resize_window(cx, window, 780.0);
    cx.read(|cx| {
        let shown = composer.read(cx);
        assert_eq!(shown.draft_text_for_test(cx), "with two files");
        assert_eq!(shown.attachment_states_for_test().len(), 2);
        assert!(chat.read(cx).pending_sends_for_test().is_empty());
    });
    assert_eq!(uploads_a.load(std::sync::atomic::Ordering::SeqCst), 3);
    assert_eq!(uploads_b.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[gpui_kit::test]
fn composer_keeps_bottom_breathing_room_and_context_strip_layout(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_thread_for_test("thread-selected".to_owned(), kitchen_sink_thread(), cx);
        });
    });

    // 1. Active thread with default `persistComposerContextStrip = false`: the composer stands
    // 4px from the bottom of the thread's card, which stands 4px from the window's.
    const SHELL_BOTTOM_CHROME_PX: f32 = 4.5;
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        let card = window.find_by_label("Message input card");
        let bottom_gap = TEST_WINDOW_HEIGHT - f32::from(card.bounds().bottom());
        assert!(
            (bottom_gap - 8.0).abs() <= 0.5,
            "the composer stands 4px inside the thread's card (got {bottom_gap:.1}px)"
        );
        assert!(
            window.try_find_by_label("Thread context").is_none(),
            "context strip stays hidden on active threads while persist_composer_context_strip is false"
        );
    });

    // 2. Enabling `persist_composer_context_strip` renders the branch/worktree row below the
    // composer card with symmetric 9px margins above and below (not stacked on top of the
    // no-strip spacer).
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_persist_composer_context_strip(true, cx);
        });
    });
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        let card = window.find_by_label("Message input card");
        let strip = window.find_by_label("Thread context");
        let top_gap = f32::from(strip.bounds().top()) - f32::from(card.bounds().bottom());
        let bottom_gap =
            (TEST_WINDOW_HEIGHT - SHELL_BOTTOM_CHROME_PX) - f32::from(strip.bounds().bottom());
        assert!(
            (8.0..=10.5).contains(&top_gap),
            "context strip top margin should be ~9px (got {top_gap:.1}px)"
        );
        assert!(
            (8.0..=10.5).contains(&bottom_gap),
            "context strip bottom margin should be ~9px without excessive padding (got {bottom_gap:.1}px)"
        );
        assert!(
            (top_gap - bottom_gap).abs() <= 1.5,
            "context strip vertical margins must be symmetric (top {top_gap:.1}px vs bottom {bottom_gap:.1}px)"
        );
    });

    // The same setting applies only after the thread has started.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.open_project_draft("proj-parity".to_owned(), None, cx);
        });
    });
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        let hero = window.find("chat-draft-hero");
        let card = window.find_by_label("Message input card");
        assert!(window.try_find_by_label("Thread context").is_none());
        assert!(
            window
                .try_find_by_label("What should we work on?")
                .is_some()
        );
        assert!(window.try_find_by_label("Attach files").is_some());
        assert!(window.try_find_by_label("Project: conn-gpui").is_none());
        let above = f32::from(card.bounds().top()) - f32::from(hero.bounds().top());
        let below = f32::from(hero.bounds().bottom()) - f32::from(card.bounds().bottom());
        assert!(
            (above - below).abs() <= 2.0,
            "draft composer must be vertically centered (above {above:.1}px vs below {below:.1}px)"
        );
    });
}

#[gpui_kit::test]
fn pending_question_card_sits_above_the_composer_and_digits_pick_its_options(
    cx: &mut TestAppContext,
) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_thread_for_test("thread-selected".to_owned(), kitchen_sink_thread(), cx);
        });
    });
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    let selected = |window: &mut Window, cx: &mut gpui_kit::App, label: &str| {
        window.render_frame(cx);
        window.find_by_label(label).selected()
    };
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        // The question is the front card of the request stack, with the pending secret request
        // waiting behind it: two requests, one card showing behind the front one.
        assert_eq!(chat.read(cx).request_stack_for_test(), (2, 1));
        // Its options sit clear of the composer card.
        let card = window.find_by_label("Message input card").bounds();
        let headless = window.find_by_label("Headless").bounds();
        assert!(
            headless.bottom() <= card.top(),
            "the question's options {headless:?} must sit above the composer card {card:?}"
        );
        assert_eq!(selected(window, cx, "VMPal"), Some(false));
        assert_eq!(selected(window, cx, "Headless"), Some(false));

        // With the keyboard in the composer's editor, digits are text, not shortcuts.
        chat.update(cx, |chat, cx| chat.focus_composer(window, cx));
        window.render_frame(cx);
        window.press("2", cx);
        assert_eq!(
            selected(window, cx, "Headless"),
            Some(false),
            "a digit typed in the editor must not pick an option"
        );
        // The typed digit is the answer now, so no option shows as picked until it is removed.
        window.press("backspace", cx);

        // With it on the panel, they pick: the number is the option, and a modified digit,
        // a number past the last option and a shifted digit do nothing.
        let vmpal = window.find_by_label("VMPal").bounds().center();
        window.pointer_move(vmpal, None, cx);
        window.pointer_down(vmpal, MouseButton::Left, cx);
        window.pointer_up(vmpal, MouseButton::Left, cx);
        assert_eq!(selected(window, cx, "VMPal"), Some(true));
        // `⌘3` is the open thread's own jump (the third row), so it opens nothing else.
        window.press("cmd-3", cx);
        window.press("3", cx);
        window.press("shift-2", cx);
        assert_eq!(selected(window, cx, "VMPal"), Some(true));
        assert_eq!(selected(window, cx, "Headless"), Some(false));
        window.press("2", cx);
        assert_eq!(selected(window, cx, "Headless"), Some(true));
        assert_eq!(selected(window, cx, "VMPal"), Some(false));
        window.press("1", cx);
        assert_eq!(selected(window, cx, "VMPal"), Some(true));
        assert_eq!(selected(window, cx, "Headless"), Some(false));
    });
}

#[gpui_kit::test]
fn pending_secret_request_is_answered_in_the_stack_with_decline_and_save_below_the_field(
    cx: &mut TestAppContext,
) {
    let (window, app) = mount_app(cx);
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    let mut thread = kitchen_sink_thread();
    thread
        .entries
        .retain(|entry| !matches!(entry, TimelineEntry::UserInputRequest { .. }));
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_thread_for_test("thread-selected".to_owned(), thread, cx);
        });
    });
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        // The secret request is the stack's only card.
        assert_eq!(chat.read(cx).request_stack_for_test(), (1, 0));
        let card = window.find_by_label("Message input card").bounds();
        let decline = window.find_by_label("Decline").bounds();
        let save = window.find_by_label("Save").bounds();
        assert!(
            decline.bottom() <= card.top() && save.bottom() <= card.top(),
            "Decline {decline:?} and Save {save:?} must sit above the composer card {card:?}"
        );
        assert!(
            decline.right() <= save.left(),
            "Decline {decline:?} comes before Save {save:?}"
        );
        assert!(
            (f32::from(decline.center().y) - f32::from(save.center().y)).abs() < 1.0,
            "Decline {decline:?} and Save {save:?} share one row"
        );
    });
}

/// Every right-panel surface exposes its controls to Nick's annotator through the AX tree: each
/// interactive element has a label, and no two elements share one path (a duplicate id).
#[gpui_kit::test]
fn every_right_panel_surface_has_labelled_unique_ax_controls(cx: &mut TestAppContext) {
    use conn_state::RightPanelTab;
    let (window, app) = mount_with_right_panel(cx);
    // Render the live terminal controls without a PTY reader waking GPUI's deterministic
    // scheduler from another thread. Selecting the tab starts a shell if no session exists.
    let terminal = cx.read(|cx| {
        app.read(cx)
            .right_panel_for_test()
            .read(cx)
            .terminal_entity()
    });
    cx.update(|cx| {
        terminal.update(cx, |panel, cx| {
            let key = panel.target_for_test().key.clone();
            panel.insert_session_for_test(key, false, cx);
        });
    });
    let interactive = |role: &str| {
        [
            "Button",
            "Tab",
            "MenuItem",
            "Switch",
            "CheckBox",
            "RadioButton",
            "Link",
            "ComboBox",
        ]
        .contains(&role)
    };
    let mut problems: Vec<String> = Vec::new();
    for tab in RightPanelTab::MENU_ORDER {
        cx.update(|cx| app.update(cx, |app, cx| app.select_right_panel_tab(tab.clone(), cx)));
        render_twice(cx, window);
        if tab == RightPanelTab::Terminal {
            assert!(cx.read(|cx| terminal.read(cx).launched_in_for_test().is_none()));
        }
        let elements = cx
            .update_window(window, |_, window, _| window.elements())
            .unwrap_or_default();
        let mut seen = std::collections::HashSet::new();
        for element in &elements {
            let path = format!("{:?}", element.path());
            if !seen.insert(path.clone()) {
                problems.push(format!("{tab:?}: duplicate AX path {path}"));
            }
            let role = element.role().map(|r| format!("{r:?}")).unwrap_or_default();
            let unlabelled = element.label().is_none_or(|l| l.trim().is_empty());
            if interactive(&role) && unlabelled && element.visible() {
                problems.push(format!("{tab:?}: {role} without a label at {path}"));
            }
        }
        eprintln!("AX audit {tab:?}: {} elements", elements.len());
    }
    assert!(problems.is_empty(), "AX problems:\n{}", problems.join("\n"));
}

/// Mounts the app on a thread without pending requests, with the composer focused. A macro, as
/// the composer's type is private to `chat`.
macro_rules! mount_with_focused_composer {
    ($cx:expr) => {{
        let cx: &mut TestAppContext = $cx;
        let (window, app) = mount_app(cx);
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                let mut thread = conn_state::ThreadState::new("thread-selected");
                thread.synchronized = true;
                app.set_shell(kitchen_sink_shell(), cx);
                app.set_thread_for_test("thread-selected".to_owned(), thread, cx);
            });
        });
        let chat = cx.read(|cx| app.read(cx).chat_for_test());
        let composer = cx.read(|cx| chat.read(cx).composer_for_test());
        let _ = cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            chat.update(cx, |chat, cx| chat.focus_composer(window, cx));
            window.render_frame(cx);
        });
        (window, composer)
    }};
}

const PASTED_THREAD_LINK: &str = "conn://thread/env-1/thr-1";

/// Runs one step in its own window update, so the textarea's events are handled before the next.
fn step(
    cx: &mut TestAppContext,
    window: gpui_kit::AnyWindowHandle,
    f: impl FnOnce(&mut Window, &mut gpui_kit::App),
) {
    cx.update_window(window, |_, window, cx| f(window, cx))
        .expect("mounted window");
}

/// Undo steps through a link that became a chip as it did before chips: the first Undo takes the
/// chip off, the next one takes the paste back, and Redo still has both steps.
#[gpui_kit::test]
fn undo_steps_through_a_pasted_link_chip_without_re_chipping(cx: &mut TestAppContext) {
    let (window, composer) = mount_with_focused_composer!(cx);
    let pasted = format!("see {PASTED_THREAD_LINK}");
    let state = |cx: &mut TestAppContext| {
        composer.read_with(cx, |composer, cx| {
            (
                composer.draft_text_for_test(cx),
                composer.inline_token_count_for_test(cx),
            )
        })
    };

    step(cx, window, |window, cx| window.input("see ", cx));
    step(cx, window, |window, cx| {
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(
            PASTED_THREAD_LINK.to_owned(),
        ));
        window.press("cmd-v", cx);
    });
    step(cx, window, |window, cx| window.render_frame(cx));
    assert_eq!(state(cx), (pasted.clone(), 1), "the pasted link is a chip");

    step(cx, window, |window, cx| window.press("cmd-z", cx));
    for _ in 0..2 {
        step(cx, window, |window, cx| window.render_frame(cx));
    }
    assert_eq!(
        state(cx),
        (pasted.clone(), 0),
        "Undo takes the chip off and the link stays plain"
    );

    step(cx, window, |window, cx| window.press("cmd-z", cx));
    assert_eq!(
        state(cx),
        ("see ".to_owned(), 0),
        "the next Undo takes the paste back"
    );

    // Redo replays both steps, so Undo pushed no new step that cleared them.
    step(cx, window, |window, cx| window.press("cmd-shift-z", cx));
    assert_eq!(state(cx), (pasted.clone(), 0), "Redo puts the paste back");
    step(cx, window, |window, cx| window.press("cmd-shift-z", cx));
    assert_eq!(state(cx), (pasted, 1), "Redo puts the chip back");
}

/// A link left plain does not keep scheduling a conversion: a context change after the user
/// edited is taken once and leaves the link (and its undo history) alone.
#[gpui_kit::test]
fn a_plain_link_does_not_reschedule_chip_conversion_on_every_render(cx: &mut TestAppContext) {
    let (window, composer) = mount_with_focused_composer!(cx);
    step(cx, window, |window, cx| {
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(
            PASTED_THREAD_LINK.to_owned(),
        ));
        window.press("cmd-v", cx);
    });
    step(cx, window, |window, cx| window.press("cmd-z", cx));
    assert_eq!(
        composer.read_with(cx, |composer, cx| composer.inline_token_count_for_test(cx)),
        0
    );

    composer.update(cx, |composer, cx| {
        composer.set_thread_directory(
            Some(std::rc::Rc::new(
                crate::chat::thread_links::ThreadDirectory::new(
                    vec!["env-1".to_owned()],
                    [("thr-1", None, "Check for Stalled Orbit Tasks")],
                ),
            )),
            cx,
        );
        // Read it before the update ends: in tests gpui draws dirty windows when effects flush,
        // so the render takes the change as soon as this update returns.
        assert!(
            composer.token_context_dirty_for_test(),
            "a thread-list change marks the token context dirty"
        );
    });
    for _ in 0..3 {
        step(cx, window, |window, cx| window.render_frame(cx));
    }
    composer.read_with(cx, |composer, cx| {
        assert!(
            !composer.token_context_dirty_for_test(),
            "the render took the context change once and nothing marked it again"
        );
        assert_eq!(
            composer.inline_token_count_for_test(cx),
            0,
            "an edited draft keeps its plain link and its undo history"
        );
    });
    step(cx, window, |window, cx| window.press("cmd-z", cx));
    assert_eq!(
        composer.read_with(cx, |composer, cx| composer.draft_text_for_test(cx)),
        ""
    );
}

// ---------------------------------------------------------------------------------------------
// Drag selection in the composer. The timeline runs under the floating composer, so a press in
// the prompt box must stay the prompt box's: when the timeline also took it as the start of a
// transcript selection, its edge auto-scroll re-sent a synthetic drag move just above the
// composer every 16ms, and the composer's selection jumped between the dragged range and the
// start of the text on every tick.
// ---------------------------------------------------------------------------------------------

/// Mounts the app on a thread with a few messages (so the timeline sits under the composer),
/// puts `text` in the focused composer and returns its visible text box. A macro, as the
/// composer's type is private to `chat`.
macro_rules! mount_composer_with_text {
    ($cx:expr, $text:expr) => {{
        let cx: &mut TestAppContext = $cx;
        let text: &str = $text;
        let (window, app) = mount_app(cx);
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.set_shell(kitchen_sink_shell(), cx);
                app.set_thread_for_test("thread-selected".to_owned(), chatty_thread(), cx);
            });
        });
        let chat = cx.read(|cx| app.read(cx).chat_for_test());
        let composer = cx.read(|cx| chat.read(cx).composer_for_test());
        step(cx, window, |window, cx| {
            window.render_frame(cx);
            chat.update(cx, |chat, cx| chat.focus_composer(window, cx));
            composer.update(cx, |c, cx| c.set_text_for_test(text, window, cx));
            window.render_frame(cx);
            window.render_frame(cx);
        });
        cx.run_until_parked();
        step(cx, window, |window, cx| window.render_frame(cx));
        let (_, visible) = composer.read_with(cx, |c, cx| c.textarea_bounds_for_test(cx));
        (window, app, composer, visible)
    }};
}

/// A thread whose messages fill the timeline behind the composer.
fn chatty_thread() -> conn_state::ThreadState {
    let mut thread = conn_state::ThreadState::new("thread-selected");
    thread.synchronized = true;
    for n in 0..12 {
        thread.entries.push(TimelineEntry::User {
            id: format!("u-{n}"),
            text: format!("Question {n}: what does the selection code do here?"),
            created_by_agent: false,
            sender: None,
            created_at: Some("2026-12-03T10:00:00.000Z".to_owned()),
            attachments: Vec::new(),
            is_steer: false,
            review_comments: Vec::new(),
            run_id: Some(format!("run-{n}")),
        });
        thread.entries.push(TimelineEntry::Assistant {
            id: format!("a-{n}"),
            markdown: format!("Answer {n}. It keeps one selection per window."),
            streaming: false,
            created_at: Some("2026-12-03T10:01:00.000Z".to_owned()),
            run_id: Some(format!("run-{n}")),
            status: conn_state::ItemStatus::Completed,
        });
    }
    thread
}

/// Line height of the composer text (`render.rs`, `.line_height(px(22.0))`).
const COMPOSER_LINE_PX: f32 = 22.0;

/// The centre of visual row `row` of the composer's visible text box, `dx` from its left edge.
fn composer_row(
    visible: gpui_kit::Bounds<gpui_kit::Pixels>,
    row: usize,
    dx: f32,
) -> gpui_kit::Point<gpui_kit::Pixels> {
    gpui_kit::point(
        visible.origin.x + gpui_kit::px(dx),
        visible.origin.y + gpui_kit::px(COMPOSER_LINE_PX * (row as f32 + 0.5)),
    )
}

/// Presses the left button at `position` with `click_count` and `modifiers`.
fn press_at(
    cx: &mut TestAppContext,
    window: gpui_kit::AnyWindowHandle,
    position: gpui_kit::Point<gpui_kit::Pixels>,
    click_count: usize,
    modifiers: gpui_kit::Modifiers,
) {
    use gpui_kit::InputEvent as _;
    step(cx, window, |window, cx| {
        window.pointer_move(position, None, cx);
        window.dispatch_event(
            gpui_kit::MouseDownEvent {
                button: MouseButton::Left,
                position,
                modifiers,
                click_count,
                first_mouse: false,
            }
            .to_platform_input(),
            cx,
        );
        window.render_frame(cx);
    });
}

/// Releases the left button at `position`.
fn release_at(
    cx: &mut TestAppContext,
    window: gpui_kit::AnyWindowHandle,
    position: gpui_kit::Point<gpui_kit::Pixels>,
    click_count: usize,
) {
    use gpui_kit::InputEvent as _;
    step(cx, window, |window, cx| {
        window.dispatch_event(
            gpui_kit::MouseUpEvent {
                button: MouseButton::Left,
                position,
                modifiers: gpui_kit::Modifiers::default(),
                click_count,
            }
            .to_platform_input(),
            cx,
        );
        window.render_frame(cx);
    });
    cx.run_until_parked();
}

/// Moves the held pointer to `position`, then lets 100ms of frames and timers run with the
/// pointer still. Panics when the selection changes while the pointer rests: that is the flicker.
macro_rules! drag_frame {
    ($cx:expr, $window:expr, $composer:expr, $position:expr) => {{
        let cx: &mut TestAppContext = $cx;
        let position = $position;
        step(cx, $window, |window, cx| {
            window.pointer_move(position, Some(MouseButton::Left), cx);
        });
        let moved = $composer.read_with(cx, |c, cx| c.selected_range_for_test(cx));
        for tick in 0..6 {
            cx.executor().advance_clock(Duration::from_millis(17));
            cx.run_until_parked();
            step(cx, $window, |window, cx| window.render_frame(cx));
            let now = $composer.read_with(cx, |c, cx| c.selected_range_for_test(cx));
            assert_eq!(
                now,
                moved,
                "the selection changed {}ms after the pointer stopped at {position:?}",
                (tick + 1) * 17
            );
        }
        moved
    }};
}

const WRAPPED_DRAFT: &str = "The quick brown fox jumps over the lazy dog and keeps running \
across the wide open field until the sun goes down behind the hills, then it walks back home \
slowly through the quiet forest while the stars come out one by one above the old oak trees \
and the river.\nSecond paragraph sits here.\nThird one is short.";

/// A forward drag over wrapped rows, the gaps between rows and the right margin selects from the
/// press to the pointer, every frame, and never the whole draft.
#[gpui_kit::test]
fn a_forward_drag_in_the_composer_selects_only_the_dragged_text(cx: &mut TestAppContext) {
    let (window, _app, composer, visible) = mount_composer_with_text!(cx, WRAPPED_DRAFT);
    let len = WRAPPED_DRAFT.len();
    let width = f32::from(visible.size.width);

    let start = composer_row(visible, 0, 60.0);
    press_at(cx, window, start, 1, gpui_kit::Modifiers::default());
    let anchor = composer.read_with(cx, |c, cx| c.selected_range_for_test(cx));
    assert!(
        anchor.is_empty() && anchor.start > 0,
        "a press places a caret: {anchor:?}"
    );
    let anchor = anchor.start;

    let path = [
        composer_row(visible, 0, 140.0),
        composer_row(visible, 0, 320.0),
        // Past the end of the row, in the right margin.
        composer_row(visible, 0, width - 2.0),
        // The boundary between rows 0 and 1.
        gpui_kit::point(
            visible.origin.x + gpui_kit::px(200.0),
            visible.origin.y + gpui_kit::px(COMPOSER_LINE_PX),
        ),
        composer_row(visible, 1, 40.0),
        composer_row(visible, 1, 260.0),
        composer_row(visible, 2, 12.0),
        composer_row(visible, 2, 180.0),
    ];
    for position in path {
        let range = drag_frame!(cx, window, composer, position);
        assert_eq!(
            range.start, anchor,
            "a forward drag keeps its start at {position:?}"
        );
        assert!(
            range.end > anchor && range.end < len,
            "a forward drag ends under the pointer, short of the end: {range:?} of {len}"
        );
    }
    let row_two = composer.read_with(cx, |c, cx| c.selected_range_for_test(cx));
    assert!(
        row_two.end > 100,
        "the last move, on the third row, selects past the first row: {row_two:?}"
    );
    release_at(cx, window, path[path.len() - 1], 1);
    assert_eq!(
        composer.read_with(cx, |c, cx| c.selected_range_for_test(cx)),
        row_two,
        "releasing keeps the dragged range"
    );
}

/// A backward drag (from the third row up to the first) keeps its end at the press.
#[gpui_kit::test]
fn a_backward_drag_in_the_composer_selects_only_the_dragged_text(cx: &mut TestAppContext) {
    let (window, _app, composer, visible) = mount_composer_with_text!(cx, WRAPPED_DRAFT);
    let len = WRAPPED_DRAFT.len();

    let start = composer_row(visible, 2, 200.0);
    press_at(cx, window, start, 1, gpui_kit::Modifiers::default());
    let anchor = composer
        .read_with(cx, |c, cx| c.selected_range_for_test(cx))
        .start;
    assert!(anchor > 0 && anchor < len);

    let path = [
        composer_row(visible, 2, 60.0),
        composer_row(visible, 1, 300.0),
        // Left of the text, in the padding.
        gpui_kit::point(
            visible.origin.x - gpui_kit::px(4.0),
            composer_row(visible, 1, 0.0).y,
        ),
        composer_row(visible, 0, 200.0),
        composer_row(visible, 0, 80.0),
    ];
    let mut last_start = anchor;
    for position in path {
        let range = drag_frame!(cx, window, composer, position);
        assert_eq!(
            range.end, anchor,
            "a backward drag keeps its end at {position:?}"
        );
        assert!(
            range.start <= last_start,
            "a backward drag only grows: {range:?}"
        );
        assert!(
            range.start > 0,
            "the drag never reaches the start: {range:?}"
        );
        last_start = range.start;
    }
    release_at(cx, window, path[path.len() - 1], 1);
}

/// A single-row draft: dragging right and back left stays on the row and on the press.
#[gpui_kit::test]
fn a_drag_on_a_single_row_draft_follows_the_pointer(cx: &mut TestAppContext) {
    let text = "fix the drag selection in the prompt box";
    let (window, _app, composer, visible) = mount_composer_with_text!(cx, text);

    press_at(
        cx,
        window,
        composer_row(visible, 0, 30.0),
        1,
        gpui_kit::Modifiers::default(),
    );
    let anchor = composer
        .read_with(cx, |c, cx| c.selected_range_for_test(cx))
        .start;
    let right = drag_frame!(cx, window, composer, composer_row(visible, 0, 160.0));
    assert_eq!(right.start, anchor);
    assert!(right.end > anchor && right.end < text.len(), "{right:?}");
    // Below the last row (the empty second row of the two-line minimum).
    let below = drag_frame!(cx, window, composer, composer_row(visible, 1, 100.0));
    assert_eq!(
        below,
        anchor..text.len(),
        "below the text extends to its end"
    );
    let left = drag_frame!(cx, window, composer, composer_row(visible, 0, 4.0));
    assert_eq!(
        left,
        0..anchor,
        "back to the left edge selects from the start to the press"
    );
    release_at(cx, window, composer_row(visible, 0, 4.0), 1);
}

/// A draft taller than the composer's eight rows scrolls; a drag inside its visible middle
/// selects the rows under the pointer, not the start of the draft or all of it.
#[gpui_kit::test]
fn a_drag_in_scrolled_composer_text_selects_the_visible_rows(cx: &mut TestAppContext) {
    let text = (1..=16)
        .map(|n| format!("line number {n:02} of the draft"))
        .collect::<Vec<_>>()
        .join("\n");
    let (window, _app, composer, visible) = mount_composer_with_text!(cx, &text);
    step(cx, window, |window, cx| {
        window.press("cmd-down", cx);
        window.render_frame(cx);
        window.render_frame(cx);
    });
    let (scrolled, visible_now) = composer.read_with(cx, |c, cx| c.textarea_bounds_for_test(cx));
    assert_eq!(visible_now, visible, "the box keeps its eight rows");
    let scrolled = scrolled.expect("laid out");
    assert!(
        scrolled.origin.y < visible.origin.y,
        "the caret at the end scrolled the draft: {scrolled:?} in {visible:?}"
    );
    // Rows 2..5 of the visible box stay clear of the input's own edge auto-scroll zones.
    press_at(
        cx,
        window,
        composer_row(visible, 5, 120.0),
        1,
        gpui_kit::Modifiers::default(),
    );
    let anchor = composer
        .read_with(cx, |c, cx| c.selected_range_for_test(cx))
        .start;
    let first_visible_line = text.find("line number 09").expect("line 9");
    assert!(
        anchor > first_visible_line,
        "the press lands on a scrolled row: {anchor}"
    );
    let mut last_start = anchor;
    for position in [
        composer_row(visible, 4, 80.0),
        composer_row(visible, 3, 160.0),
        composer_row(visible, 2, 40.0),
    ] {
        let range = drag_frame!(cx, window, composer, position);
        assert_eq!(range.end, anchor);
        assert!(
            range.start <= last_start && range.start > first_visible_line,
            "{range:?}"
        );
        last_start = range.start;
    }
    release_at(cx, window, composer_row(visible, 2, 40.0), 1);

    // A narrower thread wraps nothing of this draft, but moves the box: the selection stays, and
    // the next press lands on the row under the pointer where it is drawn now.
    let selected = composer.read_with(cx, |c, cx| c.selected_range_for_test(cx));
    resize_window(cx, window, 780.0);
    assert_eq!(
        composer.read_with(cx, |c, cx| c.selected_range_for_test(cx)),
        selected,
        "a resize keeps the selection"
    );
    let (_, moved) = composer.read_with(cx, |c, cx| c.textarea_bounds_for_test(cx));
    assert!(moved.size.width < visible.size.width, "{moved:?}");
    press_at(
        cx,
        window,
        composer_row(moved, 5, 120.0),
        1,
        gpui_kit::Modifiers::default(),
    );
    let anchor = composer
        .read_with(cx, |c, cx| c.selected_range_for_test(cx))
        .start;
    let range = drag_frame!(cx, window, composer, composer_row(moved, 3, 40.0));
    assert_eq!(range.end, anchor);
    assert!(
        range.start > first_visible_line && text[range.clone()].matches('\n').count() == 2,
        "two rows up: {range:?}"
    );
    release_at(cx, window, composer_row(moved, 3, 40.0), 1);
}

/// Resizes the window to `width` and draws until the thread is laid out for it.
fn resize_window(cx: &mut TestAppContext, window: gpui_kit::AnyWindowHandle, width: f32) {
    cx.simulate_window_resize(
        window,
        gpui_kit::size(gpui_kit::px(width), gpui_kit::px(TEST_WINDOW_HEIGHT)),
    );
    for _ in 0..3 {
        step(cx, window, |window, cx| window.render_frame(cx));
        cx.run_until_parked();
    }
}

/// Text an input method is composing survives a resize that wraps the draft again: it stays
/// marked, its candidates open at it where it is drawn, and committing it, a paste and an undo
/// each change only what they should. None of it sends the message.
#[gpui_kit::test]
fn composed_text_and_its_candidates_follow_the_caret_through_a_resize(cx: &mut TestAppContext) {
    use gpui_kit::EntityInputHandler as _;
    let draft = "a draft of enough words that it takes more than one line once the thread is as \
                 narrow as it gets beside a panel, and one in a wide one ";
    let (window, app, composer, _) = mount_composer_with_text!(cx, draft);
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    let textarea = composer.read_with(cx, |c, _| c.textarea_for_test());
    let content =
        |cx: &mut TestAppContext| composer.read_with(cx, |c, cx| c.draft_text_for_test(cx));
    step(cx, window, |window, cx| {
        window.press("cmd-down", cx);
        textarea.update(cx, |input, cx| {
            input.replace_and_mark_text_in_range(None, "にほん", None, window, cx);
        });
        window.render_frame(cx);
    });
    // The marked text, in UTF-16 units as the input method counts, and where its candidates go.
    let start = draft.encode_utf16().count();
    let candidates = |cx: &mut TestAppContext| {
        let (_, visible) = composer.read_with(cx, |c, cx| c.textarea_bounds_for_test(cx));
        let mut place = None;
        step(cx, window, |window, cx| {
            textarea.update(cx, |input, cx| {
                assert_eq!(input.marked_text_range(window, cx), Some(start..start + 3));
                place = input.bounds_for_range(start..start + 3, visible, window, cx);
            });
        });
        let place = place.expect("the marked text is laid out");
        assert!(
            place.left() >= visible.left()
                && place.right() <= visible.right()
                && place.top() >= visible.top()
                && place.bottom() <= visible.bottom() + gpui_kit::px(1.0),
            "{place:?} in {visible:?}"
        );
        (visible, place)
    };
    let row = |(visible, place): (
        gpui_kit::Bounds<gpui_kit::Pixels>,
        gpui_kit::Bounds<gpui_kit::Pixels>,
    )| (f32::from(place.top() - visible.top()) / COMPOSER_LINE_PX).floor();
    let wide = candidates(cx);
    resize_window(cx, window, 780.0);
    let narrow = candidates(cx);
    assert!(
        row(narrow) > row(wide),
        "the caret's line moved down with the text: {wide:?}, {narrow:?}"
    );
    resize_window(cx, window, super::TEST_WINDOW_WIDTH);
    assert_eq!(candidates(cx), wide, "and back");
    resize_window(cx, window, 780.0);

    step(cx, window, |window, cx| {
        textarea.update(cx, |input, cx| {
            input.replace_text_in_range(None, "日本", window, cx);
            assert_eq!(input.marked_text_range(window, cx), None);
        });
        window.render_frame(cx);
    });
    assert_eq!(content(cx), format!("{draft}日本"));
    step(cx, window, |window, cx| {
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(" pasted".to_owned()));
        window.press("cmd-v", cx);
        window.render_frame(cx);
    });
    assert_eq!(content(cx), format!("{draft}日本 pasted"));
    resize_window(cx, window, 900.0);
    step(cx, window, |window, cx| {
        window.press("cmd-z", cx);
        window.render_frame(cx);
    });
    assert_eq!(
        content(cx),
        format!("{draft}日本"),
        "undo takes the paste back"
    );
    assert!(
        cx.read(|cx| chat.read(cx).pending_sends_for_test())
            .is_empty(),
        "nothing was sent"
    );
}

/// A drag in the composer neither scrolls the timeline under it nor starts a transcript
/// selection, and a press in the transcript still selects transcript text.
#[gpui_kit::test]
fn a_composer_drag_leaves_the_transcript_alone(cx: &mut TestAppContext) {
    let (window, app, composer, visible) = mount_composer_with_text!(cx, WRAPPED_DRAFT);
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    let scroll_before = cx.read(|cx| chat.read(cx).timeline_scroll_for_test());

    press_at(
        cx,
        window,
        composer_row(visible, 0, 60.0),
        1,
        gpui_kit::Modifiers::default(),
    );
    let _ = drag_frame!(cx, window, composer, composer_row(visible, 1, 200.0));
    assert!(
        !cx.read(|cx| chat.read(cx).selection_drag_active_for_test()),
        "a press in the composer is not a transcript selection drag"
    );
    release_at(cx, window, composer_row(visible, 1, 200.0), 1);
    assert_eq!(
        cx.read(|cx| chat.read(cx).timeline_scroll_for_test()),
        scroll_before,
        "dragging in the composer does not scroll the timeline"
    );
    let transcript = cx
        .update_window(window, |_, window, cx| {
            gpui_kit::base::TextSelection::selected_text(window, cx)
        })
        .expect("window");
    assert!(
        transcript.is_empty(),
        "no transcript text selected: {transcript:?}"
    );

    // A press on the transcript above the composer still arms the transcript's drag.
    let above = gpui_kit::point(
        visible.origin.x + gpui_kit::px(40.0),
        visible.origin.y - gpui_kit::px(200.0),
    );
    press_at(cx, window, above, 1, gpui_kit::Modifiers::default());
    assert!(
        cx.read(|cx| chat.read(cx).selection_drag_active_for_test()),
        "a press on the transcript arms its selection drag"
    );
    release_at(cx, window, above, 1);
}

/// Double-click selects a word, triple-click a paragraph, Shift+click extends, Cmd+A selects all.
#[gpui_kit::test]
fn composer_word_line_shift_click_and_select_all_still_work(cx: &mut TestAppContext) {
    let text = "alpha beta gamma\nsecond paragraph";
    let (window, _app, composer, visible) = mount_composer_with_text!(cx, text);
    let selection = |cx: &mut TestAppContext| {
        composer.read_with(cx, |c, cx| {
            let range = c.selected_range_for_test(cx);
            c.draft_text_for_test(cx)[range].to_owned()
        })
    };
    // Measure where "beta" sits: a caret press, then read the offset back.
    let on_beta = composer_row(visible, 0, 60.0);
    press_at(cx, window, on_beta, 1, gpui_kit::Modifiers::default());
    release_at(cx, window, on_beta, 1);
    let caret = composer
        .read_with(cx, |c, cx| c.selected_range_for_test(cx))
        .start;
    assert!(
        (6..10).contains(&caret),
        "the press lands inside `beta`: {caret}"
    );

    press_at(cx, window, on_beta, 2, gpui_kit::Modifiers::default());
    release_at(cx, window, on_beta, 2);
    assert_eq!(selection(cx), "beta", "a double click selects the word");

    press_at(cx, window, on_beta, 3, gpui_kit::Modifiers::default());
    release_at(cx, window, on_beta, 3);
    assert_eq!(
        selection(cx),
        "alpha beta gamma",
        "a triple click selects the paragraph"
    );

    let first = composer_row(visible, 0, 4.0);
    press_at(cx, window, first, 1, gpui_kit::Modifiers::default());
    release_at(cx, window, first, 1);
    let second = composer_row(visible, 1, 60.0);
    press_at(
        cx,
        window,
        second,
        1,
        gpui_kit::Modifiers {
            shift: true,
            ..Default::default()
        },
    );
    release_at(cx, window, second, 1);
    let extended = selection(cx);
    assert!(
        extended.starts_with("alpha beta gamma\nsec") && extended.len() < text.len(),
        "Shift+click extends from the caret to the press: {extended:?}"
    );

    step(cx, window, |window, cx| window.press("cmd-a", cx));
    assert_eq!(selection(cx), text, "Cmd+A selects the whole draft");
}

// ---------------------------------------------------------------------------------------------
// The composer and the other surfaces floating over the timeline own their presses without
// hiding from hit-testing: drops, wheel scrolling, the shell's click-outside handlers and the
// timeline's selection drag all still see the pointer over them.
// ---------------------------------------------------------------------------------------------

/// The composer card's bounds in the last frame.
fn composer_card(
    cx: &mut TestAppContext,
    window: gpui_kit::AnyWindowHandle,
) -> gpui_kit::Bounds<gpui_kit::Pixels> {
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.find("chat-composer-card").bounds()
    })
    .expect("mounted window")
}

/// Sends a platform file drag of `path` over `position` and drops it there.
fn drop_file_at(
    cx: &mut TestAppContext,
    window: gpui_kit::AnyWindowHandle,
    position: gpui_kit::Point<gpui_kit::Pixels>,
    path: std::path::PathBuf,
) {
    use gpui_kit::{ExternalPaths, FileDropEvent, PlatformInput};
    for event in [
        FileDropEvent::Entered {
            position,
            paths: ExternalPaths(vec![path].into()),
        },
        FileDropEvent::Pending { position },
        FileDropEvent::Submit { position },
    ] {
        step(cx, window, |window, cx| {
            window.dispatch_event(PlatformInput::FileDrop(event), cx);
            window.render_frame(cx);
        });
    }
    cx.run_until_parked();
}

/// A file dragged in from Finder and dropped on the prompt card is attached.
#[gpui_kit::test]
fn a_file_dropped_on_the_composer_card_is_attached(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (window, app, composer, _) = mount_composer_with_text!(cx, "see the attached file");
    let (addr, _uploads) = upload_mock_server("att-dropped", 0);
    let conn = connect_mock(addr);
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    step(cx, window, |window, cx| {
        chat.update(cx, |chat, cx| {
            chat.set_environment_key(Some(format!("http://{addr}/")));
            chat.set_connection(Some(conn.clone()), cx);
        });
        composer.update(cx, |c, cx| {
            c.sync_draft_key(Some("thread:drop"), Some("thread:drop"), window, cx)
        });
    });
    let tmp = std::env::temp_dir().join(format!("conn-gpui-drop-{}.txt", std::process::id()));
    std::fs::write(&tmp, b"hello").expect("write temp file");

    let card = composer_card(cx, window);
    drop_file_at(cx, window, card.center(), tmp.clone());
    let attached = pump_until(cx, |cx| {
        !cx.read(|cx| composer.read(cx).attachment_states_for_test())
            .is_empty()
    });
    let _ = std::fs::remove_file(&tmp);
    assert!(attached, "the file dropped on the card is staged");
}

/// A drag source for a Files-tree row, in a window of its own.
struct MentionSource;

impl gpui_kit::Render for MentionSource {
    fn render(
        &mut self,
        _: &mut Window,
        _: &mut gpui_kit::Context<'_, Self>,
    ) -> impl gpui_kit::IntoElement {
        use gpui_kit::{InteractiveElement as _, StatefulInteractiveElement as _, Styled as _};
        gpui_kit::div().id("mention-source").size_full().on_drag(
            crate::panels::file_path::FileMentionDrag {
                path: "src/main.rs".to_owned(),
            },
            |_, _, _, cx| cx.new(|_| MentionPreview),
        )
    }
}

struct MentionPreview;

impl gpui_kit::Render for MentionPreview {
    fn render(
        &mut self,
        _: &mut Window,
        _: &mut gpui_kit::Context<'_, Self>,
    ) -> impl gpui_kit::IntoElement {
        gpui_kit::div()
    }
}

/// Drags a Files-tree row from a window of its own and drops it on the composer card. Returns
/// the draft afterwards.
fn drop_mention_on_card<V: 'static>(
    cx: &mut TestAppContext,
    window: gpui_kit::AnyWindowHandle,
    composer: &gpui_kit::Entity<V>,
    draft: impl Fn(&V, &gpui_kit::App) -> String,
) -> String {
    let source = cx.add_window(|_, _| MentionSource);
    let source: gpui_kit::AnyWindowHandle = source.into();
    step(cx, source, |window, cx| {
        let from = gpui_kit::point(gpui_kit::px(20.0), gpui_kit::px(20.0));
        window.pointer_down(from, MouseButton::Left, cx);
        window.pointer_move(
            gpui_kit::point(gpui_kit::px(60.0), gpui_kit::px(60.0)),
            Some(MouseButton::Left),
            cx,
        );
    });
    assert!(cx.update(|cx| cx.has_active_drag()), "the row drag started");

    let card = composer_card(cx, window);
    step(cx, window, |window, cx| {
        window.pointer_move(card.center(), Some(MouseButton::Left), cx);
        window.pointer_up(card.center(), MouseButton::Left, cx);
    });
    cx.run_until_parked();
    composer.read_with(cx, |c, cx| draft(c, cx))
}

/// A Files-tree row dropped on the prompt card of an open thread becomes a mention.
#[gpui_kit::test]
fn a_file_row_dropped_on_the_composer_card_becomes_a_mention(cx: &mut TestAppContext) {
    let (window, _app, composer, _) = mount_composer_with_text!(cx, "look at");
    let draft = drop_mention_on_card(cx, window, &composer, |c, cx| c.draft_text_for_test(cx));
    let mention = crate::panels::file_path::mention("src/main.rs");
    assert!(
        draft.contains(mention.trim()),
        "the dropped row is a mention: {draft:?} (wanted {mention:?})"
    );
}

/// The same drop works on a new thread's draft composer.
#[gpui_kit::test]
fn a_file_row_dropped_on_a_new_thread_composer_becomes_a_mention(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(two_project_shell(), cx);
            app.set_thread_for_test("thread-selected".to_owned(), kitchen_sink_thread(), cx);
        });
    });
    step(cx, window, |window, cx| {
        app.update(cx, |app, cx| {
            app.open_project_draft("proj-other".to_owned(), Some(window), cx);
        });
        window.render_frame(cx);
    });
    cx.run_until_parked();
    assert!(
        cx.read(|cx| app.read(cx).open_draft_for_test().is_some()),
        "a draft is open"
    );
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    let composer = cx.read(|cx| chat.read(cx).composer_for_test());
    let draft = drop_mention_on_card(cx, window, &composer, |c, cx| c.draft_text_for_test(cx));
    let mention = crate::panels::file_path::mention("src/main.rs");
    assert!(
        draft.contains(mention.trim()),
        "the dropped row is a mention in the draft: {draft:?} (wanted {mention:?})"
    );
}

/// A transcript selection dragged down onto the composer card starts the timeline's bottom
/// auto-scroll, which speeds up as the pointer goes deeper; the auto-scroll's own pointer moves
/// do not take the speed back to theirs.
#[gpui_kit::test]
fn a_transcript_drag_onto_the_composer_scrolls_the_timeline_down(cx: &mut TestAppContext) {
    let (window, app, _composer, visible) = mount_composer_with_text!(cx, "draft");
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    // Scroll up so there is timeline below to reveal.
    chat.update(cx, |chat, cx| chat.scroll_timeline_by_for_test(-600.0, cx));
    settle_frames(cx, window);
    let card = composer_card(cx, window);

    let on_transcript = gpui_kit::point(
        visible.origin.x + gpui_kit::px(40.0),
        visible.origin.y - gpui_kit::px(260.0),
    );
    press_at(cx, window, on_transcript, 1, gpui_kit::Modifiers::default());
    assert!(cx.read(|cx| chat.read(cx).selection_drag_active_for_test()));

    // Just above the card: the edge zone's shallow end.
    let near_edge = gpui_kit::point(card.center().x, card.top() - gpui_kit::px(20.0));
    step(cx, window, |window, cx| {
        window.pointer_move(near_edge, Some(MouseButton::Left), cx);
    });
    let slow = cx
        .read(|cx| chat.read(cx).selection_autoscroll_delta_for_test())
        .expect("the bottom edge scrolls");
    assert!(slow > 0.0, "it scrolls down: {slow}");

    // On the card, well past the edge: faster, and it stays that fast between moves.
    let on_card = gpui_kit::point(card.center().x, card.top() + gpui_kit::px(40.0));
    step(cx, window, |window, cx| {
        window.pointer_move(on_card, Some(MouseButton::Left), cx);
    });
    let fast = cx
        .read(|cx| chat.read(cx).selection_autoscroll_delta_for_test())
        .expect("the composer counts as past the bottom edge");
    assert!(fast > slow, "deeper is faster: {fast} after {slow}");
    let before = cx.read(|cx| chat.read(cx).timeline_scroll_for_test());
    for _ in 0..6 {
        cx.executor().advance_clock(Duration::from_millis(17));
        cx.run_until_parked();
        step(cx, window, |window, cx| window.render_frame(cx));
    }
    assert_eq!(
        cx.read(|cx| chat.read(cx).selection_autoscroll_delta_for_test()),
        Some(fast),
        "the auto-scroll's own moves keep the user's speed"
    );
    let after = cx.read(|cx| chat.read(cx).timeline_scroll_for_test());
    // The offset runs negative as the timeline scrolls toward its end.
    assert!(
        after.y < before.y,
        "the timeline scrolled down: {before:?} -> {after:?}"
    );

    release_at(cx, window, on_card, 1);
    assert!(!cx.read(|cx| chat.read(cx).selection_drag_active_for_test()));
    assert_eq!(
        cx.read(|cx| chat.read(cx).selection_autoscroll_delta_for_test()),
        None
    );
}

/// Renders a few frames with timers run in between.
fn settle_frames(cx: &mut TestAppContext, window: gpui_kit::AnyWindowHandle) {
    for _ in 0..4 {
        step(cx, window, |window, cx| window.render_frame(cx));
        cx.run_until_parked();
    }
}

/// A click in the prompt still closes the shell's open menus, as a click anywhere else does.
#[gpui_kit::test]
fn a_click_in_the_composer_closes_an_open_shell_menu(cx: &mut TestAppContext) {
    let (window, app, _composer, visible) = mount_composer_with_text!(cx, "draft");
    app.update(cx, |app, cx| app.open_right_panel_add_menu_for_test(cx));
    settle_frames(cx, window);
    assert!(cx.read(|cx| app.read(cx).right_panel_add_menu_open_for_test()));

    let in_prompt = composer_row(visible, 0, 120.0);
    press_at(cx, window, in_prompt, 1, gpui_kit::Modifiers::default());
    release_at(cx, window, in_prompt, 1);
    assert!(
        !cx.read(|cx| app.read(cx).right_panel_add_menu_open_for_test()),
        "the click in the composer closed the menu"
    );
}

/// The wheel over the card scrolls an overflowing draft, and the timeline when the draft fits.
#[gpui_kit::test]
fn the_wheel_over_the_composer_scrolls_the_draft_or_the_timeline(cx: &mut TestAppContext) {
    use gpui_kit::{ScrollDelta, point, px};
    // A short draft: the wheel scrolls the timeline under the card.
    let (window, app, _composer, _) = mount_composer_with_text!(cx, "short draft");
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    let before = cx.read(|cx| chat.read(cx).timeline_scroll_for_test());
    step(cx, window, |window, cx| {
        window.scroll(
            "chat-composer-card",
            ScrollDelta::Pixels(point(px(0.0), px(120.0))),
            cx,
        );
    });
    settle_frames(cx, window);
    let after = cx.read(|cx| chat.read(cx).timeline_scroll_for_test());
    // The offset runs toward zero as the timeline scrolls toward its start.
    assert!(
        after.y > before.y,
        "the timeline scrolled up under a short draft: {before:?} -> {after:?}"
    );

    // A long draft scrolled to its end: the wheel scrolls the draft back up.
    let text = (1..=16)
        .map(|n| format!("line number {n:02} of the draft"))
        .collect::<Vec<_>>()
        .join("\n");
    let (window, _app, composer, visible) = mount_composer_with_text!(cx, &text);
    step(cx, window, |window, cx| {
        window.press("cmd-down", cx);
        window.render_frame(cx);
    });
    let top = |cx: &mut TestAppContext| {
        composer
            .read_with(cx, |c, cx| c.textarea_bounds_for_test(cx))
            .0
            .expect("laid out")
            .origin
            .y
    };
    let scrolled = top(cx);
    assert!(
        scrolled < visible.origin.y,
        "the long draft is scrolled to its end"
    );
    step(cx, window, |window, cx| {
        window.scroll(
            "chat-composer-card",
            ScrollDelta::Pixels(point(px(0.0), px(66.0))),
            cx,
        );
    });
    settle_frames(cx, window);
    assert!(top(cx) > scrolled, "the wheel scrolled the draft up");
}

/// A press and drag on the request stack is the stack's: it arms no transcript selection drag.
#[gpui_kit::test]
fn a_drag_on_the_request_stack_is_not_a_transcript_selection(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_thread_for_test("thread-selected".to_owned(), kitchen_sink_thread(), cx);
        });
    });
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    settle_frames(cx, window);
    let stack = cx
        .update_window(window, |_, window, cx| {
            window.render_frame(cx);
            // The front card: the pending question.
            window.find("question-banner-input-1").bounds()
        })
        .expect("mounted window");
    let at = gpui_kit::point(
        stack.left() + gpui_kit::px(24.0),
        stack.top() + gpui_kit::px(24.0),
    );
    press_at(cx, window, at, 1, gpui_kit::Modifiers::default());
    step(cx, window, |window, cx| {
        window.pointer_move(
            gpui_kit::point(
                at.x + gpui_kit::px(80.0),
                stack.bottom() + gpui_kit::px(60.0),
            ),
            Some(MouseButton::Left),
            cx,
        );
    });
    assert!(
        !cx.read(|cx| chat.read(cx).selection_drag_active_for_test()),
        "a press on the request stack is the stack's"
    );
    assert_eq!(
        cx.read(|cx| chat.read(cx).selection_autoscroll_delta_for_test()),
        None
    );
    release_at(cx, window, at, 1);
}

/// A drag that starts on the composer's footer and runs up over the transcript selects none of
/// the transcript behind the card.
#[gpui_kit::test]
fn a_drag_from_the_composer_footer_selects_no_transcript_text(cx: &mut TestAppContext) {
    let (window, app, _composer, visible) = mount_composer_with_text!(cx, "draft");
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    let card = composer_card(cx, window);
    // The footer's bottom padding, between the attach button and the right-hand controls.
    let footer = gpui_kit::point(
        card.left() + gpui_kit::px(160.0),
        card.bottom() - gpui_kit::px(4.0),
    );
    press_at(cx, window, footer, 1, gpui_kit::Modifiers::default());
    for dy in [40.0, 120.0, 240.0, 320.0] {
        step(cx, window, |window, cx| {
            window.pointer_move(
                gpui_kit::point(footer.x, visible.origin.y - gpui_kit::px(dy)),
                Some(MouseButton::Left),
                cx,
            );
        });
    }
    let selected = cx
        .update_window(window, |_, window, cx| {
            gpui_kit::base::TextSelection::selected_text(window, cx)
        })
        .expect("window");
    assert!(
        selected.is_empty(),
        "no transcript text selected: {selected:?}"
    );
    assert!(!cx.read(|cx| chat.read(cx).selection_drag_active_for_test()));
    release_at(cx, window, footer, 1);
}

/// `Compact context` in the context meter's popover sends `/compact` to the selected thread as
/// its own message, which the provider runs as a compaction turn. The button used to emit the
/// `/compact` menu command, which only leaves text in the draft, so a click sent nothing.
#[gpui_kit::test]
async fn compact_context_in_the_context_meter_sends_compact_to_the_thread(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (http_base_url, tags, dispatched) = super::queue_tray::spawn_dispatch_server();
    let (window, app) = mount_app_with_server(
        cx,
        Some(crate::live::StartupServer {
            config: ServerConfig {
                http_base_url,
                credential: Credential::Bearer("test-token".to_owned()),
            },
            label: None,
            orbit_server_id: None,
        }),
    );
    wait_for_tag(&tags, "subscribeServerConfig");
    // A Claude thread: the fixture's `claudeAgent` advertises `/compact`.
    let mut shell = kitchen_sink_shell();
    for thread in &mut shell.threads {
        if thread.id.as_str() == "thread-selected" {
            thread.provider_instance_id = "claudeAgent".to_owned();
            thread.model_selection.model = serde_json::Value::String("claude-opus-5-5".to_owned());
        }
    }
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(shell, cx);
            app.set_server_config_for_test(super::fixture_server_config(), cx);
            let mut thread = conn_state::ThreadState::new("thread-selected");
            thread.synchronized = true;
            app.set_thread_for_test("thread-selected".to_owned(), thread, cx);
        });
    });
    cx.run_until_parked();
    let composer = cx.update(|cx| app.read(cx).chat_for_test().read(cx).composer_for_test());
    // The thread reports no usage, and a thread sync clears the meter: show it, open its
    // popover and click in one frame.
    cx.update_window(window, |_, window, cx| {
        composer.update(cx, |composer, cx| {
            composer.set_context_window(Some(Default::default()), cx);
            composer.meter_click(cx);
        });
        window.render_frame(cx);
        window.click("composer-context-compact", cx);
    })
    .expect("mounted window");

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let command = loop {
        cx.run_until_parked();
        match dispatched.recv_timeout(Duration::from_millis(50)) {
            Ok(command) if command["type"] == "message.dispatch" => break command,
            Ok(_) | Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(err) => panic!("the server stopped hearing commands: {err}"),
        }
        assert!(
            std::time::Instant::now() < deadline,
            "Compact context sent no message to the thread"
        );
    };
    assert_eq!(command["threadId"], "thread-selected");
    assert_eq!(command["text"], "/compact");
    assert_eq!(command["attachments"], json!([]));
    assert_eq!(command["dispatchMode"]["type"], "start_immediately");
}

/// A Claude thread against a loopback server that refuses each command once the returned gate
/// is signalled, with `draft` typed in its composer and `Compact context` clicked. Returns once
/// the server has the `/compact`, before its refusal.
fn compact_against_a_refusing_server(
    cx: &mut TestAppContext,
    draft: &str,
) -> (
    gpui_kit::AnyWindowHandle,
    gpui_kit::Entity<crate::app::ConnMacApp>,
    std::sync::Arc<tokio::sync::Notify>,
) {
    use super::annotation_queue::{DispatchReply, Seen, spawn_mock_server};

    cx.executor().allow_parking();
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let (http_base_url, seen) =
        spawn_mock_server(DispatchReply::RefuseWhen(std::sync::Arc::clone(&gate)));
    let (window, app) = mount_app_with_server(
        cx,
        Some(crate::live::StartupServer {
            config: ServerConfig {
                http_base_url,
                credential: Credential::Bearer("test-token".to_owned()),
            },
            label: None,
            orbit_server_id: None,
        }),
    );
    let next = |cx: &mut TestAppContext, matches: &dyn Fn(&Seen) -> bool| -> Seen {
        for _ in 0..400 {
            cx.run_until_parked();
            if let Ok(event) = seen.recv_timeout(Duration::from_millis(25))
                && matches(&event)
            {
                return event;
            }
        }
        panic!("the server never heard the expected request");
    };
    next(cx, &|event| {
        *event == Seen::Tag("subscribeServerConfig".to_owned())
    });
    let mut shell = kitchen_sink_shell();
    for thread in &mut shell.threads {
        if thread.id.as_str() == "thread-selected" {
            thread.provider_instance_id = "claudeAgent".to_owned();
            thread.model_selection.model = serde_json::Value::String("claude-opus-5-5".to_owned());
        }
    }
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(shell, cx);
            app.set_server_config_for_test(super::fixture_server_config(), cx);
            let mut thread = conn_state::ThreadState::new("thread-selected");
            thread.synchronized = true;
            app.set_thread_for_test("thread-selected".to_owned(), thread, cx);
        });
    });
    cx.run_until_parked();
    let composer = cx.update(|cx| app.read(cx).chat_for_test().read(cx).composer_for_test());
    cx.update_window(window, |_, window, cx| {
        composer.update(cx, |composer, cx| {
            composer.set_text_for_test(draft, window, cx)
        });
    })
    .expect("mounted window");
    cx.run_until_parked();
    cx.update_window(window, |_, window, cx| {
        composer.update(cx, |composer, cx| {
            composer.set_context_window(Some(Default::default()), cx);
            composer.meter_click(cx);
        });
        window.render_frame(cx);
        window.click("composer-context-compact", cx);
    })
    .expect("mounted window");
    let Seen::Dispatch(command) = next(cx, &|event| matches!(event, Seen::Dispatch(_))) else {
        unreachable!("waited for a dispatch");
    };
    assert_eq!(command["text"], "/compact");
    (window, app, gate)
}

/// Lets the app take the server's answer until no send waits for one.
fn settle_sends(cx: &mut TestAppContext, app: &gpui_kit::Entity<crate::app::ConnMacApp>) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        cx.run_until_parked();
        if app.read_with(cx, |app, _| app.sends_in_flight_for_test()) == 0 {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the send never got an answer"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A `Compact context` refused after the user moved to another thread leaves the original
/// thread's parked draft exactly as typed, and the other thread's composer empty.
#[gpui_kit::test]
fn a_refused_compact_after_switching_threads_leaves_the_parked_draft(cx: &mut TestAppContext) {
    const DRAFT: &str = "half-typed reply";
    let (window, app, gate) = compact_against_a_refusing_server(cx, DRAFT);
    let composer = cx.update(|cx| app.read(cx).chat_for_test().read(cx).composer_for_test());
    assert_eq!(
        app.read_with(cx, |app, _| app.sends_in_flight_for_test()),
        1,
        "the /compact waits for the server"
    );
    app.update(cx, |app, cx| app.select_thread("thread-pinned", cx));
    super::settle_timeline(cx, window);
    assert_eq!(
        app.read_with(cx, |app, _| app.sends_in_flight_for_test()),
        1,
        "the refusal has not arrived before the thread switch"
    );
    gate.notify_one();
    settle_sends(cx, &app);
    assert_eq!(
        composer.read_with(cx, |composer, cx| composer.draft_text_for_test(cx)),
        "",
        "the other thread's composer stays empty"
    );
    let parked = composer.read_with(cx, |composer, _| {
        composer.parked_text_for_test("thread:thread-selected")
    });
    assert_eq!(
        parked.as_deref(),
        Some(DRAFT),
        "the parked draft is exactly what was typed"
    );

    app.update(cx, |app, cx| app.select_thread("thread-selected", cx));
    super::settle_timeline(cx, window);
    assert_eq!(
        composer.read_with(cx, |composer, cx| composer.draft_text_for_test(cx)),
        DRAFT
    );
}

/// Selects `instance_id` in a mounted composer, types `/goal` and picks the highlighted entry.
/// Returns the draft afterwards.
fn pick_goal_from_slash_menu(
    instance_id: &str,
    driver: Option<&str>,
) -> impl FnOnce(&mut TestAppContext) -> String {
    let instance_id = instance_id.to_owned();
    let driver = driver.map(str::to_owned);
    move |cx: &mut TestAppContext| {
        let (window, app) = mount_app(cx);
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                let mut thread = conn_state::ThreadState::new("thread-selected");
                thread.synchronized = true;
                app.set_shell(kitchen_sink_shell(), cx);
                app.set_server_config_for_test(super::fixture_server_config(), cx);
                app.set_thread_for_test("thread-selected".to_owned(), thread, cx);
            });
        });
        let chat = cx.read(|cx| app.read(cx).chat_for_test());
        let composer = cx.read(|cx| chat.read(cx).composer_for_test());
        step(cx, window, |window, cx| {
            window.render_frame(cx);
            chat.update(cx, |chat, cx| chat.focus_composer(window, cx));
            composer.update(cx, |composer, cx| {
                composer.set_model_selection(
                    Some(instance_id),
                    driver,
                    "model".to_owned(),
                    None,
                    cx,
                );
            });
            window.render_frame(cx);
        });
        step(cx, window, |window, cx| window.input("/goal", cx));
        step(cx, window, |window, cx| window.render_frame(cx));
        step(cx, window, |window, cx| window.press("enter", cx));
        step(cx, window, |window, cx| window.render_frame(cx));
        composer.read_with(cx, |composer, cx| composer.draft_text_for_test(cx))
    }
}

/// `/goal` is offered for Claude, Codex and Antigravity threads, and picking it fills `/goal ` like the
/// other `/` entries.
#[gpui_kit::test]
fn picking_goal_in_the_slash_menu_fills_the_draft_for_claude(cx: &mut TestAppContext) {
    let draft = pick_goal_from_slash_menu("claudeAgent", None)(cx);
    assert_eq!(draft, "/goal ");
}

#[gpui_kit::test]
fn picking_goal_in_the_slash_menu_fills_the_draft_for_codex(cx: &mut TestAppContext) {
    let draft = pick_goal_from_slash_menu("codex", None)(cx);
    assert_eq!(draft, "/goal ");
}

#[gpui_kit::test]
fn picking_goal_in_the_slash_menu_fills_the_draft_for_antigravity(cx: &mut TestAppContext) {
    // The fixture's Antigravity is switched off, so its driver comes with the selection.
    let draft = pick_goal_from_slash_menu("antigravity", Some("antigravity"))(cx);
    assert_eq!(draft, "/goal ");
}

/// Grok has no native goals: the menu has no `/goal`, so Enter picks nothing.
#[gpui_kit::test]
fn the_slash_menu_has_no_goal_for_grok(cx: &mut TestAppContext) {
    let draft = pick_goal_from_slash_menu("grok", Some("grok"))(cx);
    assert_eq!(draft, "/goal", "nothing was picked");
}
