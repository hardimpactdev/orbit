//! One bridge switch in the app. Legacy `mcp_connect` / `mcp_call` reach the page of the panel
//! registered as `mcp-addon` when it holds the bridge, whose service session is bound to the
//! owner's MCP scope and project folder; and every bridged host, shown or parked, binds its
//! session to its owner's MCP scope rather than its panel id. The service runs the MCP servers
//! themselves (`conn-panel-service`'s multi-process tests prove that half).

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use conn_panel_browser::panel_session::{AutoService, PanelSessions};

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
    gpui_kit::Entity<crate::app::ConnMacApp>,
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

/// The tools the MCP page under test was asked to run, in order.
static CALLED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// The registered address of the MCP page under test.
const MCP_URL: &str = "https://mcp.orbit.test/";

/// The tool name of a host tool-call script.
fn tool_call(expression: &str) -> Option<String> {
    let tail = &expression[expression.rfind("})(")? + 3..];
    let mut tool = serde_json::Deserializer::from_str(tail).into_iter::<String>();
    tool.next()?.ok()
}

/// Stands in for the MCP Client page: it records the tools it is asked to run.
struct McpPage;

impl Cdp for McpPage {
    fn send(&self, method: &str, params: Value) -> CdpFuture {
        assert_eq!(method, "Runtime.evaluate");
        let expression = params["expression"].as_str().unwrap_or_default().to_owned();
        Box::pin(async move {
            let tool = tool_call(&expression).ok_or("not a tool call")?;
            CALLED
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(tool);
            Ok(json!({ "result": { "value": null } }))
        })
    }

    fn on_event(&self, _: EventListener) -> Subscription {
        Subscription::new(|| {})
    }
}

fn install_service(cx: &mut TestAppContext) -> Arc<AutoService> {
    let service = AutoService::new();
    cx.update(|cx| PanelSessions::install(service.clone(), None, cx));
    service
}

/// The MCP context the service holds for `host`'s session.
fn session_mcp(
    service: &AutoService,
    cx: &mut TestAppContext,
    host: &gpui_kit::Entity<crate::panels::web_panel::WebPanelHost>,
) -> Option<conn_panel_browser::panel_service::McpContextConfig> {
    let session = cx.read(|cx| host.read(cx).session_id())?;
    service.session(session)?.config.mcp_context
}

/// `mcp_connect` then `mcp_call` in the shown thread reach the page of the MCP panel the Hub
/// panel registry serves under `mcp-addon`, whose session holds the switch and is bound to the
/// owner's project and its folder.
#[cfg(feature = "panel-mcp")]
#[gpui_kit::test]
async fn legacy_mcp_actions_run_through_to_a_result_in_a_bridged_mcp_addon(
    cx: &mut TestAppContext,
) {
    use crate::panels::web_panel::TestPanelPages;

    cx.executor().allow_parking();
    CALLED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clear();
    let temp = tempfile::TempDir::new().expect("tempdir");
    let _user = crate::panels::addons::set_test_panels_dir(temp.path().join("user-panels"));
    let _store = conn_mcp_client::disk::set_test_store_path(temp.path().join("mcp.json"));
    let project_root = temp.path().join("project");
    std::fs::create_dir_all(&project_root).expect("project folder");
    let service = install_service(cx);
    let (window, app) = mount_two_thread_app_at(cx, &project_root);
    cx.update(|cx| {
        cx.set_global(TestPanelPages {
            make_page: |_| Arc::new(McpPage),
            loaded: false,
        });
        app.update(cx, |app, cx| {
            app.learn_primary_environment_for_test("env-a", cx);
            app.select_thread("thread-selected", cx);
        });
    });
    let fetch = crate::orbit_sync::tests::panel_fetch(
        1,
        2,
        json!([{
            "id": "mcp-addon", "driver": "orbit", "url": MCP_URL,
            "capabilities": ["api.send"],
            "tools": [ { "name": "connect_server" }, { "name": "call_tool" } ]
        }]),
    );
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.apply_orbit_profile_fetch_for_test(fetch, cx);
        })
    });
    render_frames(cx, window);
    cx.run_until_parked();

    for (request_id, body) in [
        (
            "req-connect",
            json!({ "mcpServer": { "name": "Fixture", "command": "fixture" } }),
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
        cx.run_until_parked();
        let host = cx.read(|cx| {
            app.read(cx)
                .right_panel_for_test()
                .read(cx)
                .addon_host_for_test("mcp-addon")
                .expect("the MCP page is mounted")
        });
        assert!(
            cx.read(|cx| host.read(cx).bridge_for_test()).is_some(),
            "the page holds a bridge session"
        );
        let context = session_mcp(&service, cx, &host).expect("the session's MCP context");
        assert_eq!(
            context.scope,
            conn_panel_browser::panel_service::McpEditorScope::Project("env-a:proj-parity".into()),
            "the owner's project"
        );
        assert!(
            context.folder_bound,
            "a primary project thread binds its folder"
        );
        assert_eq!(
            context
                .workspace_root
                .as_deref()
                .and_then(|p| p.canonicalize().ok()),
            project_root.canonicalize().ok(),
            "the owner's project folder"
        );
        cx.update(|cx| host.update(cx, |host, cx| host.page_loaded_for_test(cx)));
        cx.run_until_parked();
        let _ = reply.await;
    }
    assert_eq!(
        *CALLED.lock().unwrap_or_else(PoisonError::into_inner),
        vec!["connect_server".to_owned(), "call_tool".to_owned()],
        "both actions reached the page"
    );
    cx.update(|cx| cx.remove_global::<TestPanelPages>());
}

/// Two owners each hold a bridged panel that is not the MCP panel. Shown or parked, each host's
/// session keeps its own owner's MCP scope, across thread switches, and a host made for a parked
/// owner by an agent call gets that owner's scope too.
#[cfg(feature = "panel-mcp")]
#[gpui_kit::test]
async fn every_bridged_host_keeps_its_owners_mcp_scope_shown_or_parked(cx: &mut TestAppContext) {
    use conn_panel_browser::panel_service::McpEditorScope;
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
    let _store = conn_mcp_client::disk::set_test_store_path(temp.path().join("mcp.json"));

    let service = install_service(cx);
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
    cx.run_until_parked();
    let selected = cx.read(|cx| app.read(cx).panel_owner_for_test("thread-selected"));
    let other = cx.read(|cx| app.read(cx).panel_owner_for_test("thread-other"));
    let host_of = |cx: &mut TestAppContext, owner: &conn_state::PanelOwner| {
        cx.read(|cx| {
            app.read(cx)
                .right_panel_for_test()
                .read(cx)
                .owner_addon_host_for_test(owner, "bridge-fixture")
        })
    };
    let check = |cx: &mut TestAppContext, owner: &conn_state::PanelOwner, own: &str| {
        let host = host_of(cx, owner).expect("the owner's bridged host");
        let context = session_mcp(&service, cx, &host).expect("a bound MCP context");
        assert_eq!(
            context.scope,
            McpEditorScope::Project(own.to_owned()),
            "{own}"
        );
        cx.read(|cx| host.read(cx).session_id())
    };
    let (selected_key, other_key) = ("env-a:proj-parity", "env-a:proj-other");
    let selected_session = check(cx, &selected, selected_key);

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
    cx.run_until_parked();
    let other_session = check(cx, &other, other_key);
    assert_ne!(
        other_session, selected_session,
        "each owner has its own session"
    );
    assert_eq!(check(cx, &selected, selected_key), selected_session);

    // Switch to the other owner and back: each host keeps its own scope and session.
    for thread in ["thread-other", "thread-selected", "thread-other"] {
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.select_thread(thread, cx);
                app.select_right_panel_tab(tab.clone(), cx);
            });
        });
        render_frames(cx, window);
        cx.run_until_parked();
        assert_eq!(check(cx, &selected, selected_key), selected_session);
        assert_eq!(check(cx, &other, other_key), other_session);
    }
}
