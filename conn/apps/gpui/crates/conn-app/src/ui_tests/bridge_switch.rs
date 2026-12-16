//! One bridge switch in the app. Legacy `mcp_connect` / `mcp_call` run through to a result in the
//! panel registered as `mcp-addon` when it holds the bridge, packaged or not, and every bridged
//! host, shown or parked, takes its MCP scope from its owner rather than its panel id.

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use conn_preview_driver::{Cdp, CdpFuture, EventListener, Subscription};
use gpui_kit::TestAppContext;
use serde_json::{Value, json};

use super::{
    ThreadSeedSpec, make_thread_shell, mount_app, mount_two_thread_app, panel_request,
    render_frames, two_project_shell,
};

/// The two-thread app with every project and worktree at `root`, a folder that exists, so a
/// local MCP program can start in the project folder.
fn mount_two_thread_app_at(
    cx: &mut TestAppContext,
    root: &Path,
) -> (
    gpui_kit::AnyWindowHandle,
    gpui_kit::Entity<crate::app::ConnApp>,
) {
    let (window, app) = mount_app(cx);
    let mut shell = two_project_shell();
    shell.threads.push(make_thread_shell(ThreadSeedSpec {
        id: "thread-other",
        project_id: "proj-other",
        title: "Other project thread",
        status: "completed",
        activity_run_status: None,
        pinned_at: None,
        settled_at: None,
        pending_kind: None,
    }));
    let root = root.to_string_lossy().into_owned();
    for project in &mut shell.projects {
        project.workspace_root.clone_from(&root);
    }
    for thread in &mut shell.threads {
        thread.worktree_path = None;
    }
    shell.synchronized = true;
    cx.update(|cx| app.update(cx, |app, cx| app.set_shell(shell, cx)));
    (window, app)
}

/// The bridge of the page under test, as `setBridge` would hand it to the page.
static BRIDGE: Mutex<Option<(String, String)>> = Mutex::new(None);

fn fixture_command() -> String {
    format!(
        "python3 -u {}/../../../../crates/conn-mcp-client/tests/fixtures/bridge_mcp_server.py",
        env!("CARGO_MANIFEST_DIR")
    )
}

/// The tool name and arguments of a host tool-call script.
fn tool_call(expression: &str) -> Option<(String, Value)> {
    let tail = &expression[expression.rfind("})(")? + 3..];
    let mut tool = serde_json::Deserializer::from_str(tail).into_iter::<String>();
    let name = tool.next()?.ok()?;
    let rest = tail[tool.byte_offset()..].trim_start().strip_prefix(',')?;
    let args = serde_json::Deserializer::from_str(rest)
        .into_iter::<Value>()
        .next()?
        .ok()?;
    Some((name, args))
}

/// Acts as the MCP Client page does: `connect_server` and `call_tool` become one `agentConnect`
/// or `agentCall` on the panel's bridge, in the MCP scope the host gave the page.
struct McpPage {
    project_key: String,
}

impl Cdp for McpPage {
    fn send(&self, method: &str, params: Value) -> CdpFuture {
        assert_eq!(method, "Runtime.evaluate");
        let expression = params["expression"].as_str().unwrap_or_default().to_owned();
        let project_key = self.project_key.clone();
        Box::pin(async move {
            let (tool, mut body) = tool_call(&expression).ok_or("not a tool call")?;
            body["action"] = json!(match tool.as_str() {
                "connect_server" => "agentConnect",
                "call_tool" => "agentCall",
                other => return Err(format!("unexpected tool {other}")),
            });
            body["projectKey"] = json!(project_key);
            let (url, token) = BRIDGE
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
                .ok_or("no bridge")?;
            let reply = conn_ui::RT
                .spawn(async move {
                    reqwest::Client::new()
                        .post(format!("{url}/mcp"))
                        .bearer_auth(token)
                        .json(&body)
                        .send()
                        .await
                        .map_err(|e| e.to_string())?
                        .json::<Value>()
                        .await
                        .map_err(|e| e.to_string())
                })
                .await
                .map_err(|e| e.to_string())??;
            Ok(match reply["error"].as_str() {
                Some(error) => json!({ "exceptionDetails": { "text": error } }),
                None => json!({ "result": { "value": reply["result"]["agent"].clone() } }),
            })
        })
    }

    fn on_event(&self, _: EventListener) -> Subscription {
        Subscription::new(|| {})
    }
}

fn write_mcp_panel(dir: &Path) {
    std::fs::create_dir_all(dir.join("dist")).expect("panel dir");
    std::fs::write(dir.join("dist/index.html"), "<!doctype html>").expect("entry");
    std::fs::write(
        dir.join("conn-panel.json"),
        r#"{ "id": "mcp-addon", "name": "MCP", "entry": "dist/index.html",
             "capabilities": ["api.send"],
             "tools": [ { "name": "connect_server" }, { "name": "call_tool" } ] }"#,
    )
    .expect("manifest");
}

/// `mcp_connect` then `mcp_call` in the shown thread, through the panel's bridge to a real stdio
/// MCP server, for the packaged MCP panel and for a local registration under `mcp-addon`.
#[cfg(feature = "panel-mcp")]
#[gpui_kit::test]
async fn legacy_mcp_actions_run_through_to_a_result_in_a_bridged_mcp_addon(
    cx: &mut TestAppContext,
) {
    use crate::panels::web_panel::TestPanelPages;

    cx.executor().allow_parking();
    for packaged in [true, false] {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let resources = temp.path().join("Conn.app/Contents/Resources/panels");
        let user = temp.path().join("user-panels");
        if packaged {
            write_mcp_panel(&resources.join("mcp-addon"));
        } else {
            write_mcp_panel(&user.join("mcp-addon"));
        }
        let store_file = temp.path().join("mcp.json");
        let _user = crate::panels::addons::set_test_panels_dir(user);
        let _bundle =
            crate::panels::addons::set_test_bundled_panels_dir(packaged.then_some(resources));
        let _store = conn_mcp_client::disk::set_test_store_path(store_file.clone());

        let project_root = temp.path().join("project");
        std::fs::create_dir_all(&project_root).expect("project folder");
        let (window, app) = mount_two_thread_app_at(cx, &project_root);
        cx.update(|cx| {
            cx.set_global(TestPanelPages {
                make_page: |context| {
                    Arc::new(McpPage {
                        project_key: context.mcp.project_key.clone().unwrap_or_default(),
                    })
                },
                loaded: false,
            });
            app.update(cx, |app, cx| {
                app.learn_primary_environment_for_test("env-a", cx);
                app.select_thread("thread-selected", cx);
            });
        });
        render_frames(cx, window);
        let addon = cx.read(|cx| {
            let panel = app.read(cx).right_panel_for_test().read(cx);
            let addons = panel.addons_arc();
            addons
                .iter()
                .find(|addon| addon.manifest.id == "mcp-addon")
                .cloned()
                .expect("mcp-addon registered")
        });
        assert_eq!(addon.bundled, packaged);

        let mut answers = Vec::new();
        for (request_id, body) in [
            (
                "req-connect",
                json!({ "mcpServer": { "name": "Fixture", "command": fixture_command() } }),
            ),
            (
                "req-call",
                json!({ "mcpCall": { "tool": "cwd", "arguments": {}, "server": "Fixture" } }),
            ),
        ] {
            let mut request = json!({
                "requestId": request_id, "threadId": "thread-selected", "panel": "mcp",
                "focusWindow": false
            });
            if let (Some(target), Some(extra)) = (request.as_object_mut(), body.as_object()) {
                target.extend(extra.clone());
            }
            let reply = cx.update(|cx| {
                app.update(cx, |app, cx| {
                    app.dispatch_agent_panel_request_for_test(panel_request(request), None, cx)
                })
            });
            render_frames(cx, window);
            let host = cx.read(|cx| {
                app.read(cx)
                    .right_panel_for_test()
                    .read(cx)
                    .addon_host_for_test("mcp-addon")
                    .expect("the MCP page is mounted")
            });
            let bridge = cx.read(|cx| host.read(cx).bridge_for_test());
            assert!(
                bridge.is_some(),
                "packaged={packaged}: the page holds the bridge"
            );
            *BRIDGE.lock().unwrap_or_else(PoisonError::into_inner) = bridge;
            cx.update(|cx| host.update(cx, |host, cx| host.page_loaded_for_test(cx)));
            cx.run_until_parked();
            let answer = reply.await.expect("panel response").panel;
            assert!(
                answer.ok,
                "packaged={packaged} {request_id}: {:?}",
                answer.error
            );
            answers.push(answer);
        }
        let connected = answers[0].mcp.as_ref().expect("typed connect result");
        assert!(
            serde_json::to_string(connected)
                .expect("connect result")
                .contains("who"),
            "packaged={packaged}: {connected:?}"
        );
        let called = answers[1].mcp_call.as_ref().expect("typed call result");
        let folder = called.content[0]["text"].as_str().unwrap_or_default();
        assert_eq!(
            Path::new(folder).canonicalize().ok(),
            project_root.canonicalize().ok(),
            "packaged={packaged}: the program ran in the owner's project folder: {called:?}"
        );
        cx.update(|cx| cx.remove_global::<TestPanelPages>());
    }
}

async fn mcp_servers(bridge: &(String, String), project_key: &str) -> Value {
    let (url, token) = bridge.clone();
    let project_key = project_key.to_owned();
    conn_ui::RT
        .spawn(async move {
            reqwest::Client::new()
                .post(format!("{url}/mcp"))
                .bearer_auth(token)
                .json(&json!({ "action": "servers", "projectKey": project_key }))
                .send()
                .await
                .expect("bridge answer")
                .json::<Value>()
                .await
                .expect("JSON answer")
        })
        .await
        .expect("request task")
}

/// Two owners each hold a bridged panel that is not the MCP panel. Shown or parked, each host
/// keeps its own owner's MCP scope and refuses the other's, across thread switches, and a host
/// made for a parked owner by an agent call gets that owner's scope too.
#[cfg(feature = "panel-mcp")]
#[gpui_kit::test]
async fn every_bridged_host_keeps_its_owners_mcp_scope_shown_or_parked(cx: &mut TestAppContext) {
    use conn_state::RightPanelTab;

    cx.executor().allow_parking();
    let temp = tempfile::TempDir::new().expect("tempdir");
    let user = temp.path().join("user-panels");
    let dir = user.join("bridge-fixture");
    std::fs::create_dir_all(dir.join("dist")).expect("panel dir");
    std::fs::write(dir.join("dist/index.html"), "<!doctype html>").expect("entry");
    std::fs::write(
        dir.join("conn-panel.json"),
        r#"{ "id": "bridge-fixture", "name": "Bridge fixture", "entry": "dist/index.html",
             "capabilities": ["api.send"],
             "tools": [ { "name": "ping" } ] }"#,
    )
    .expect("manifest");
    let _user = crate::panels::addons::set_test_panels_dir(user);
    let _bundle = crate::panels::addons::set_test_bundled_panels_dir(None);
    let _store = conn_mcp_client::disk::set_test_store_path(temp.path().join("mcp.json"));

    let (window, app) = mount_two_thread_app(cx);
    let tab = RightPanelTab::Addon("bridge-fixture".to_owned());
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.learn_primary_environment_for_test("env-a", cx);
            app.select_thread("thread-selected", cx);
            app.select_right_panel_tab(tab.clone(), cx);
        });
    });
    render_frames(cx, window);
    let selected = cx.read(|cx| app.read(cx).panel_owner_for_test("thread-selected"));
    let other = cx.read(|cx| app.read(cx).panel_owner_for_test("thread-other"));
    let host_of = |cx: &mut TestAppContext, owner: &conn_state::PanelOwner| {
        cx.read(|cx| {
            app.read(cx)
                .right_panel_for_test()
                .read(cx)
                .owner_addon_host_for_test(owner, "bridge-fixture")
                .and_then(|host| host.read(cx).bridge_for_test())
        })
    };
    let selected_bridge = host_of(cx, &selected).expect("the shown owner's bridged host");
    let (selected_key, other_key) = ("env-a:proj-parity", "env-a:proj-other");
    let check = |bridge: (String, String), own: &'static str, foreign: &'static str| async move {
        let own_answer = mcp_servers(&bridge, own).await;
        assert!(own_answer["error"].is_null(), "{own}: {own_answer}");
        let foreign_answer = mcp_servers(&bridge, foreign).await;
        assert!(
            foreign_answer["error"]
                .as_str()
                .is_some_and(|e| e.contains("no longer bound")),
            "{own} host refuses {foreign}: {foreign_answer}"
        );
    };
    check(selected_bridge.clone(), selected_key, other_key).await;

    // An agent call for the other, hidden owner makes its own parked host with its scope.
    let _pending = cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.dispatch_agent_panel_request_for_test(
                panel_request(json!({
                    "requestId": "req-parked", "threadId": "thread-other", "panel": "addon",
                    "addonId": "bridge-fixture", "addonAction": "call_tool", "addonTool": "ping",
                    "focusWindow": false
                })),
                None,
                cx,
            )
        })
    });
    render_frames(cx, window);
    let other_bridge = host_of(cx, &other).expect("the parked owner's bridged host");
    assert_ne!(other_bridge, selected_bridge, "each owner has its own host");
    check(other_bridge.clone(), other_key, selected_key).await;
    check(selected_bridge.clone(), selected_key, other_key).await;

    // Switch to the other owner and back: each host keeps its own scope.
    for thread in ["thread-other", "thread-selected", "thread-other"] {
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.select_thread(thread, cx);
                app.select_right_panel_tab(tab.clone(), cx);
            });
        });
        render_frames(cx, window);
        let shown_selected = host_of(cx, &selected).expect("selected host kept");
        let shown_other = host_of(cx, &other).expect("other host kept");
        check(shown_selected, selected_key, other_key).await;
        check(shown_other, other_key, selected_key).await;
    }
}
