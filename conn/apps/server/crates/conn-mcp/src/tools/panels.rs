//! Panels on connected desktops: the calling thread's own, and those in windows, which belong to
//! no thread. Browser tab automation needs preview.

use super::{Args, Cx, ToolError, ToolResult, bool_arg, fail, str_arg};
use crate::ports::{OpenPanels, PanelGroupReply, PanelsPort};
use conn_contract::{
    AgentPanelKind, AgentPanelRequest, AgentPanelTarget, from_json,
    source::{
        OpenPanel, PanelGroupAction, PanelGroupAnswer, PanelIdKind, PanelWindow, WindowPanelKind,
    },
};
use serde_json::{Value, json};
use std::time::Duration;

pub(super) async fn open(cx: &Cx<'_>, args: &Args) -> ToolResult {
    let mut decoded = args.clone();
    super::trim_non_blank(
        &mut decoded,
        &[
            "url",
            "tabId",
            "profileId",
            "panelId",
            "window",
            "mac",
            "addonId",
        ],
    )?;
    let args = &decoded;
    if !args.contains_key("panel") && !args.contains_key("panelId") {
        return Err(ToolError::InvalidParams(
            "Missing key\n  at [\"panel\"]".into(),
        ));
    }
    let caller = cx.require_thread("This tool")?;
    cx.writing_caller().await?;
    let broker = cx
        .config()
        .features
        .panels
        .as_deref()
        .ok_or_else(|| fail("capability_denied", "Panel requests are not supported."))?;
    let invalid = |message: &str| ToolError::Message(message.to_owned());
    if let Some(id) = str_arg(args, "panelId") {
        if args
            .keys()
            .any(|key| !matches!(key.as_str(), "panelId" | "focusWindow"))
        {
            return Err(invalid(
                "panelId shows a panel that is open. Pass it alone or with focusWindow.",
            ));
        }
        return show_entry(broker, caller, id, args).await;
    }
    let panel = str_arg(args, "panel").unwrap_or_default();
    if let Some(window) = str_arg(args, "window") {
        return open_in_window(cx, broker, caller, panel, window, args).await;
    }
    if args.contains_key("mac") {
        return Err(invalid("mac applies with window \"new\" only."));
    }
    if panel == "addon" || args.contains_key("addonId") {
        return Err(invalid(
            "addon and addonId open an add-on in a window: pass both with window. In this thread, panel_call_tool opens an add-on.",
        ));
    }
    let browser = panel == "browser";
    if !browser
        && ["url", "tabId", "profileId"]
            .iter()
            .any(|key| str_arg(args, key).is_some())
    {
        return Err(invalid(
            "url, tabId and profileId apply to the browser panel only.",
        ));
    }
    if panel != "database" && args.contains_key("sql") {
        return Err(invalid("sql applies to the database panel only."));
    }
    if panel != "devices" && args.contains_key("target") {
        return Err(invalid("target applies to the devices panel only."));
    }
    let target = args.get("target").map(devices_target).transpose()?;
    if str_arg(args, "url").is_some() && str_arg(args, "tabId").is_some() {
        return Err(invalid("Pass url or tabId, not both."));
    }
    if browser && !broker.has_desktop() {
        return Err(invalid(
            "No Conn desktop app is connected to this server, so nothing can show the browser. Ask the user to open Conn on their Mac.",
        ));
    }
    let panel_kind = match panel {
        "browser" => AgentPanelKind::Browser,
        "database" => AgentPanelKind::Database,
        "mcp" => AgentPanelKind::Mcp,
        "diff" => AgentPanelKind::Diff,
        "files" => AgentPanelKind::Files,
        "terminal" => AgentPanelKind::Terminal,
        "devices" => AgentPanelKind::Devices,
        _ => return Err(super::internal("Unknown panel kind")),
    };
    if browser && (args.contains_key("url") || args.contains_key("tabId")) {
        cx.require_preview()?;
        return browser_tab(cx, broker, caller, args).await;
    }
    let request = AgentPanelRequest {
        request_id: "pending".into(),
        thread_id: caller.thread_id.clone(),
        panel: panel_kind,
        tab_id: None,
        sql: str_arg(args, "sql").map(str::to_owned),
        connection: None,
        run: None,
        mcp_server: None,
        mcp_call: None,
        addon_id: None,
        addon_action: None,
        addon_tool: None,
        addon_args: None,
        target,
        focus_window: bool_arg(args, "focusWindow").unwrap_or(true),
    };
    let shown = broker.show(request, Duration::from_secs(15)).await;
    if panel_kind == AgentPanelKind::Devices {
        return devices_result(shown);
    }
    let shown = shown.map_err(|e| ToolError::Message(e.message))?;
    Ok(json!({"panel":panel,"shownOn":shown.device_name.unwrap_or_else(|| "Conn desktop".into())}))
}

const PANEL_TIMEOUT: Duration = Duration::from_secs(15);

/// The request around a [`PanelGroupAction`], which says the rest.
fn group_request(
    caller: &crate::ThreadCaller,
    panel: AgentPanelKind,
    focus_window: bool,
) -> AgentPanelRequest {
    AgentPanelRequest {
        request_id: "pending".into(),
        thread_id: caller.thread_id.clone(),
        panel,
        tab_id: None,
        sql: None,
        connection: None,
        run: None,
        mcp_server: None,
        mcp_call: None,
        addon_id: None,
        addon_action: None,
        addon_tool: None,
        addon_args: None,
        target: None,
        focus_window,
    }
}

/// The id of one open tab or panel, as a tool that needs one takes it.
fn entry_id(id: &str) -> Result<String, ToolError> {
    match PanelIdKind::of(id) {
        Some(PanelIdKind::Tab | PanelIdKind::Panel) => Ok(id.to_owned()),
        Some(PanelIdKind::Group) => Err(ToolError::Message(format!(
            "{id} is a whole window. Pass the id of one of its panels, from panel_list_tools."
        ))),
        None => Err(ToolError::Message(format!(
            "{id} is not the id of an open panel. Those start with tab- or panel-, and panel_list_tools lists them."
        ))),
    }
}

/// `panelId` when it is an open panel's, or `None` when it is an add-on's.
fn open_entry(id: Option<&str>) -> Result<Option<String>, ToolError> {
    id.filter(|id| PanelIdKind::of(id).is_some())
        .map(entry_id)
        .transpose()
}

/// A Mac answered an action with the answer to another one.
fn mismatched(mac: &str) -> ToolError {
    ToolError::Message(format!(
        "{mac} answered with something else than was asked. It may run another version of Conn."
    ))
}

async fn show_entry(
    broker: &dyn PanelsPort,
    caller: &crate::ThreadCaller,
    id: &str,
    args: &Args,
) -> ToolResult {
    let action = PanelGroupAction::Show { id: entry_id(id)? };
    let focus = bool_arg(args, "focusWindow").unwrap_or(true);
    let PanelGroupReply { mac, answer } = broker
        .ask_owner(
            group_request(caller, AgentPanelKind::Addon, focus),
            action,
            PANEL_TIMEOUT,
        )
        .await
        .map_err(|e| ToolError::Message(e.message))?;
    match answer {
        PanelGroupAnswer::Shown => Ok(json!({"panelId": id, "shownOn": mac})),
        _ => Err(mismatched(&mac)),
    }
}

/// `panel_open` with `window`: a new panel in a new window on one Mac, or in the window of a group.
async fn open_in_window(
    cx: &Cx<'_>,
    broker: &dyn PanelsPort,
    caller: &crate::ThreadCaller,
    panel: &str,
    window: &str,
    args: &Args,
) -> ToolResult {
    let invalid = |message: &str| ToolError::Message(message.to_owned());
    if ["sql", "target", "tabId", "profileId"]
        .iter()
        .any(|key| args.contains_key(*key))
    {
        return Err(invalid(
            "sql, target, tabId and profileId do not apply with window.",
        ));
    }
    let url = str_arg(args, "url").map(str::to_owned);
    if panel != "browser" && url.is_some() {
        return Err(invalid("url applies to the browser panel only."));
    }
    let addon = str_arg(args, "addonId").map(str::to_owned);
    if panel != "addon" && addon.is_some() {
        return Err(invalid("addonId applies to the addon panel only."));
    }
    let (kind, wanted) = match panel {
        "browser" => (AgentPanelKind::Browser, WindowPanelKind::Browser { url }),
        "database" => (AgentPanelKind::Database, WindowPanelKind::Database),
        "mcp" => (AgentPanelKind::Mcp, WindowPanelKind::Mcp),
        "devices" => (AgentPanelKind::Devices, WindowPanelKind::Devices),
        "addon" => {
            let addon_id = addon
                .filter(|id| PanelIdKind::of(id).is_none())
                .ok_or_else(|| {
                    invalid("addon needs addonId: the id of an add-on from panel_list_tools.")
                })?;
            (AgentPanelKind::Addon, WindowPanelKind::Addon { addon_id })
        }
        _ => {
            return Err(ToolError::Message(format!(
                "{panel} belongs to a thread, so it cannot be in a window of its own. Open it without window."
            )));
        }
    };
    let mac = str_arg(args, "mac").map(str::to_owned);
    let new = window == "new";
    if !new && PanelIdKind::of(window) != Some(PanelIdKind::Group) {
        return Err(invalid(
            "window takes \"new\" or the id of a group, which starts with group-. panel_list_tools lists the groups.",
        ));
    }
    if !new && mac.is_some() {
        return Err(invalid(
            "mac applies with window \"new\" only. A group is on one Mac already.",
        ));
    }
    if args.contains_key("url") {
        cx.require_preview()?;
    }
    let focus = bool_arg(args, "focusWindow").unwrap_or(true);
    let request = group_request(caller, kind, focus);
    let opened = if new {
        let action = PanelGroupAction::Open {
            window: PanelWindow::New,
            panel: wanted,
        };
        broker.open_window(request, action, mac, PANEL_TIMEOUT)
    } else {
        let action = PanelGroupAction::Open {
            window: PanelWindow::Group { id: window.into() },
            panel: wanted,
        };
        broker.ask_owner(request, action, PANEL_TIMEOUT)
    };
    let PanelGroupReply { mac, answer } =
        opened.await.map_err(|e| ToolError::Message(e.message))?;
    match answer {
        PanelGroupAnswer::Opened { panel_id, group_id } => Ok(json!({
            "panel": panel,
            "panelId": panel_id,
            "groupId": group_id,
            "shownOn": mac,
        })),
        _ => Err(mismatched(&mac)),
    }
}

pub(super) async fn close(cx: &Cx<'_>, args: &Args) -> ToolResult {
    let mut decoded = args.clone();
    super::trim_non_blank(&mut decoded, &["panelId", "groupId"])?;
    let args = &decoded;
    let caller = cx.require_thread("panel_close")?;
    cx.writing_caller().await?;
    let broker = cx
        .config()
        .features
        .panels
        .as_deref()
        .ok_or_else(|| fail("capability_denied", "Panel requests are not supported."))?;
    let (key, id) = match (str_arg(args, "panelId"), str_arg(args, "groupId")) {
        (Some(panel), None) => ("panelId", entry_id(panel)?),
        (None, Some(group)) if PanelIdKind::of(group) == Some(PanelIdKind::Group) => {
            ("groupId", group.to_owned())
        }
        (None, Some(group)) => {
            return Err(ToolError::Message(format!(
                "{group} is not the id of a group. Those start with group-, and panel_list_tools lists them."
            )));
        }
        _ => {
            return Err(ToolError::Message(
                "Pass either panelId, for one panel, or groupId, for a whole window.".into(),
            ));
        }
    };
    let PanelGroupReply { mac, answer } = broker
        .ask_owner(
            group_request(caller, AgentPanelKind::Addon, false),
            PanelGroupAction::Close { id: id.clone() },
            PANEL_TIMEOUT,
        )
        .await
        .map_err(|e| ToolError::Message(e.message))?;
    match answer {
        PanelGroupAnswer::Closed { window_closed } => {
            Ok(json!({(key): id, "mac": mac, "windowClosed": window_closed}))
        }
        _ => Err(mismatched(&mac)),
    }
}

/// `open` in the answer of `panel_list_tools`.
fn open_json(open: OpenPanels) -> Value {
    fn entry(panel: OpenPanel) -> Value {
        conn_contract::to_json(&panel)
    }
    let (mut tabs, mut groups) = (Vec::new(), Vec::new());
    for on in open.macs {
        tabs.extend(on.tabs.into_iter().map(|tab| {
            let mut tab = entry(tab);
            tab["mac"] = json!(on.mac);
            tab
        }));
        groups.extend(on.groups.into_iter().map(|group| {
            json!({
                "id": group.id,
                "mac": on.mac,
                "display": group.display,
                "panels": group.panels.into_iter().map(entry).collect::<Vec<_>>(),
            })
        }));
    }
    let unanswered: Vec<_> = open
        .unanswered
        .into_iter()
        .map(|silent| json!({"mac": silent.mac, "reason": silent.reason}))
        .collect();
    json!({"tabs": tabs, "groups": groups, "unanswered": unanswered})
}

/// The tools of one open tab or panel, in the shape of the add-on catalog.
async fn list_entry_tools(
    broker: &dyn PanelsPort,
    caller: &crate::ThreadCaller,
    id: String,
) -> ToolResult {
    let PanelGroupReply { mac, answer } = broker
        .ask_owner(
            group_request(caller, AgentPanelKind::Addon, false),
            PanelGroupAction::ListTools { id: id.clone() },
            ADDON_LIST_TOOLS_TIMEOUT,
        )
        .await
        .map_err(|e| ToolError::Message(e.message))?;
    let PanelGroupAnswer::Tools { panel } = answer else {
        return Err(mismatched(&mac));
    };
    Ok(json!({
        "panels": [{
            "id": id,
            "name": panel.title,
            "kind": panel.kind,
            "needsProject": panel.needs_project,
            "tools": panel.tools,
        }],
        "shownOn": mac,
    }))
}

/// The Mac `panel_open` connects Devices to. The desktop resolves it: it alone knows which Mac
/// hosts this server's threads and which Macs Devices lists.
fn devices_target(target: &Value) -> Result<AgentPanelTarget, ToolError> {
    let invalid = |message: &str| {
        Err(ToolError::InvalidParams(format!(
            "{message}\n  at [\"target\"]"
        )))
    };
    let known = |key: &String| matches!(key.as_str(), "kind" | "name");
    if !target
        .as_object()
        .is_some_and(|target| target.keys().all(known))
    {
        return invalid("Expected an object with kind, and name for kind \"node\"");
    }
    let name = target.get("name");
    match target["kind"].as_str() {
        Some("thread_host") if name.is_none() => {}
        Some("thread_host") => return invalid("name applies to kind \"node\" only"),
        Some("node") => match name.and_then(Value::as_str) {
            Some(name) if !name.trim().is_empty() && name.len() <= MAX_NODE_NAME => {}
            _ => return invalid("kind \"node\" needs the name of one Mac"),
        },
        _ => return invalid("Expected kind \"thread_host\" or \"node\""),
    }
    from_json(target.clone()).map_err(super::internal)
}

/// The longest node name the Hub takes.
const MAX_NODE_NAME: usize = 63;

/// How Devices stands. A desktop that refused, or answered nothing in time, is `failed` with its
/// reason; only a missing desktop fails the call, as for every panel.
fn devices_result(
    shown: Result<conn_contract::AgentPanelResponse, crate::ports::PanelPortError>,
) -> ToolResult {
    let shown = match shown {
        Ok(shown) => shown,
        Err(e) if e.reason == "no_desktop" => return Err(ToolError::Message(e.message)),
        Err(e) => {
            let mut reason = e.message;
            if e.reason == "timeout" {
                reason.push_str(" It may run an older Conn.");
            }
            return Ok(json!({"panel":"devices","status":"failed","reason":reason}));
        }
    };
    let status = shown.devices_status.ok_or_else(|| {
        ToolError::Message(
            "The Conn desktop answered without saying how Devices stands. It may run an older Conn."
                .into(),
        )
    })?;
    Ok(json!({
        "panel": "devices",
        "status": status,
        "shownOn": shown.device_name.unwrap_or_else(|| "Conn desktop".into()),
    }))
}

/// Timeout for `panel_list_tools` desktop relay.
const ADDON_LIST_TOOLS_TIMEOUT: Duration = Duration::from_secs(15);
/// Timeout for `panel_call_tool` desktop relay (covers `WebPanelHost::invoke_tool`'s 30s timeout).
const ADDON_CALL_TOOL_TIMEOUT: Duration = Duration::from_secs(35);

pub(super) async fn list_tools(cx: &Cx<'_>, args: &Args) -> ToolResult {
    let mut decoded = args.clone();
    super::trim_non_blank(&mut decoded, &["panelId"])?;
    let args = &decoded;
    let caller = cx.require_thread("panel_list_tools")?;
    cx.writing_caller().await?;
    let broker = cx
        .config()
        .features
        .panels
        .as_deref()
        .ok_or_else(|| fail("capability_denied", "Panel requests are not supported."))?;
    if !broker.has_desktop() {
        return Err(ToolError::Message(
            "No Conn desktop app is connected to this server, so Conn cannot list panel tools. Ask the user to open Conn on their Mac.".into(),
        ));
    }
    if let Some(id) = open_entry(str_arg(args, "panelId"))? {
        return list_entry_tools(broker, caller, id).await;
    }
    let panel_filter = str_arg(args, "panelId").map(str::to_owned);
    let request = AgentPanelRequest {
        request_id: "pending".into(),
        thread_id: caller.thread_id.clone(),
        panel: AgentPanelKind::Addon,
        tab_id: None,
        sql: None,
        connection: None,
        run: None,
        mcp_server: None,
        mcp_call: None,
        addon_id: panel_filter.clone(),
        addon_action: Some("list_tools".into()),
        addon_tool: None,
        addon_args: None,
        target: None,
        focus_window: false,
    };
    let catalog = async {
        broker
            .show(request, ADDON_LIST_TOOLS_TIMEOUT)
            .await
            .map_err(|e| e.message)
            .and_then(|shown| addon_catalog(shown, panel_filter.as_deref()))
    };
    if panel_filter.is_some() {
        return catalog.await.map_err(ToolError::Message);
    }
    let list = group_request(caller, AgentPanelKind::Addon, false);
    let (catalog, open) = tokio::join!(catalog, broker.open_panels(list, ADDON_LIST_TOOLS_TIMEOUT));
    // Each is answered without the other. The call fails when neither is there.
    let mut result = match (catalog, &open) {
        (Ok(catalog), _) => catalog,
        (Err(reason), Ok(open)) if !open.macs.is_empty() => {
            json!({"panels": [], "panelsError": reason})
        }
        (Err(mut reason), open) => {
            match open {
                Ok(open) => {
                    for silent in &open.unanswered {
                        reason.push_str(&format!(" {}: {}", silent.mac, silent.reason));
                    }
                }
                Err(e) if e.reason == "no_desktop" => {}
                Err(e) => reason.push_str(&format!(" {}", e.message)),
            }
            return Err(ToolError::Message(reason));
        }
    };
    match open {
        Ok(open) => result["open"] = open_json(open),
        // Only older desktops are connected: the answer stays the add-ons alone.
        Err(e) if e.reason == "no_desktop" => {}
        Err(e) => result["openError"] = json!(e.message),
    }
    Ok(result)
}

/// The add-ons in a desktop's answer to `list_tools`, or only the one `filter` names. An add-on
/// whose id reads as an open panel's cannot be called, so it is named in `conflicts` instead.
fn addon_catalog(
    shown: conn_contract::AgentPanelResponse,
    filter: Option<&str>,
) -> Result<Value, String> {
    const INVALID: &str = "The Conn desktop returned an invalid panel_list_tools catalog.";
    let raw = shown.addon_result.ok_or(
        "The Conn desktop answered panel_list_tools without a catalog. It may run an older Conn.",
    )?;
    let version = raw.get("panelsVersion").and_then(Value::as_i64);
    let mut panels = match raw {
        Value::Array(items) => items,
        Value::Object(mut obj) => match obj.remove("panels") {
            Some(Value::Array(items)) => items,
            _ => return Err(INVALID.into()),
        },
        _ => return Err(INVALID.into()),
    };
    if let Some(filter) = filter {
        let resolved = if filter == "api"
            && !panels
                .iter()
                .any(|entry| entry.get("id").and_then(Value::as_str) == Some("api"))
        {
            "api-addon"
        } else {
            filter
        };
        panels.retain(|entry| entry.get("id").and_then(Value::as_str) == Some(resolved));
    }
    let (conflicts, panels): (Vec<_>, Vec<_>) = panels.into_iter().partition(|entry| {
        let id = entry.get("id").and_then(Value::as_str);
        id.is_some_and(|id| PanelIdKind::of(id).is_some())
    });
    let mut result = json!({
        "panels": panels,
        "panelsVersion": version,
        "shownOn": shown.device_name.unwrap_or_else(|| "Conn desktop".into()),
    });
    if !conflicts.is_empty() {
        let conflicts = conflicts.iter().map(|entry| {
            json!({
                "id": entry["id"],
                "name": entry.get("name").unwrap_or(&entry["id"]),
                "reason": "Ids that start with tab-, group- or panel- are kept for open panels, so agents cannot use this add-on. Rename its id.",
            })
        });
        result["conflicts"] = conflicts.collect();
    }
    Ok(result)
}

pub(super) async fn call_tool(cx: &Cx<'_>, args: &Args) -> ToolResult {
    let mut decoded = args.clone();
    super::trim_non_blank(&mut decoded, &["panelId", "tool"])?;
    let args = &decoded;
    let caller = cx.require_thread("panel_call_tool")?;
    cx.writing_caller().await?;
    let broker = cx
        .config()
        .features
        .panels
        .as_deref()
        .ok_or_else(|| fail("capability_denied", "Panel requests are not supported."))?;
    if !broker.has_desktop() {
        return Err(ToolError::Message(
            "No Conn desktop app is connected to this server, so nothing can run panel tools. Ask the user to open Conn on their Mac.".into(),
        ));
    }
    let panel_id = str_arg(args, "panelId")
        .ok_or_else(|| ToolError::Message("panelId is required.".into()))?;
    let tool_name =
        str_arg(args, "tool").ok_or_else(|| ToolError::Message("tool is required.".into()))?;
    if let Some(id) = open_entry(Some(panel_id))? {
        let arguments = args.get("arguments").and_then(Value::as_object);
        let action = PanelGroupAction::CallTool {
            id,
            tool: tool_name.to_owned(),
            arguments: arguments.cloned().unwrap_or_default(),
        };
        let focus = bool_arg(args, "focusWindow").unwrap_or(true);
        let PanelGroupReply { mac, answer } = broker
            .ask_owner(
                group_request(caller, AgentPanelKind::Addon, focus),
                action,
                ADDON_CALL_TOOL_TIMEOUT,
            )
            .await
            .map_err(|e| ToolError::Message(e.message))?;
        let PanelGroupAnswer::Called { result } = answer else {
            return Err(mismatched(&mac));
        };
        return Ok(json!({
            "panelId": panel_id,
            "tool": tool_name,
            "shownOn": mac,
            "result": result,
        }));
    }
    let tool_args = args.get("arguments").cloned().unwrap_or_else(|| json!({}));
    let request = AgentPanelRequest {
        request_id: "pending".into(),
        thread_id: caller.thread_id.clone(),
        panel: AgentPanelKind::Addon,
        tab_id: None,
        sql: None,
        connection: None,
        run: None,
        mcp_server: None,
        mcp_call: None,
        addon_id: Some(panel_id.to_owned()),
        addon_action: Some("call_tool".into()),
        addon_tool: Some(tool_name.to_owned()),
        addon_args: Some(tool_args),
        target: None,
        focus_window: bool_arg(args, "focusWindow").unwrap_or(true),
    };
    let shown = broker
        .show(request, ADDON_CALL_TOOL_TIMEOUT)
        .await
        .map_err(|e| ToolError::Message(e.message))?;
    let result = shown.addon_result.ok_or_else(|| {
        ToolError::Message(
            "The Conn desktop ran the panel tool but sent no result. It may run an older Conn."
                .into(),
        )
    })?;
    Ok(json!({
        "panelId": panel_id,
        "tool": tool_name,
        "shownOn": shown.device_name.unwrap_or_else(|| "Conn desktop".into()),
        "result": result,
    }))
}

pub(super) async fn set_route(cx: &Cx<'_>, args: &Args) -> ToolResult {
    let mut decoded = args.clone();
    super::trim_non_blank(&mut decoded, &["panelId"])?;
    let args = &decoded;
    let caller = cx.require_thread("panel_set_route")?;
    cx.writing_caller().await?;
    let broker = cx
        .config()
        .features
        .panels
        .as_deref()
        .ok_or_else(|| fail("capability_denied", "Panel requests are not supported."))?;
    if !broker.has_desktop() {
        return Err(ToolError::Message(
            "No Conn desktop app is connected to this server, so Conn cannot switch panel routes. Ask the user to open Conn on their Mac.".into(),
        ));
    }
    let panel_id = str_arg(args, "panelId")
        .ok_or_else(|| ToolError::Message("panelId is required.".into()))?;
    if PanelIdKind::of(panel_id).is_some() {
        return Err(ToolError::Message(format!(
            "{panel_id} is an open panel. panel_set_route takes the id of an add-on, from panels in panel_list_tools."
        )));
    }
    let next_url: Option<String> = match args.get("url") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(ToolError::InvalidParams(
                    "url must not be blank; pass null to reset to the default route.".into(),
                ));
            }
            Some(trimmed.to_owned())
        }
        Some(_) => {
            return Err(ToolError::InvalidParams(
                "url must be a string or null.".into(),
            ));
        }
    };
    let request = AgentPanelRequest {
        request_id: "pending".into(),
        thread_id: caller.thread_id.clone(),
        panel: AgentPanelKind::Addon,
        tab_id: None,
        sql: None,
        connection: None,
        run: None,
        mcp_server: None,
        mcp_call: None,
        addon_id: Some(panel_id.to_owned()),
        addon_action: Some("set_route".into()),
        addon_tool: None,
        addon_args: Some(json!({ "url": next_url })),
        target: None,
        focus_window: bool_arg(args, "focusWindow").unwrap_or(false),
    };
    let shown = broker
        .show(request, ADDON_LIST_TOOLS_TIMEOUT)
        .await
        .map_err(|e| ToolError::Message(e.message))?;
    let raw = shown.addon_result.ok_or_else(|| {
        ToolError::Message(
            "The Conn desktop answered panel_set_route without route details. It may run an older Conn."
                .into(),
        )
    })?;
    let mut result = match raw {
        Value::Object(obj) => obj,
        _ => {
            return Err(ToolError::Message(
                "The Conn desktop returned an invalid panel_set_route result.".into(),
            ));
        }
    };
    result.insert("panelId".into(), json!(panel_id));
    result.insert(
        "shownOn".into(),
        json!(shown.device_name.unwrap_or_else(|| "Conn desktop".into())),
    );
    Ok(Value::Object(result))
}

/// How long `panel_open` waits for the desktop tab the Browser panel makes to register.
const DESKTOP_TAB_WAIT: Duration = Duration::from_secs(10);

/// `panel_open` for the browser with a `url` or a `tabId`: the thread's desktop tab, through the
/// desktop relay (`conn_preview::relay`). `tabId` shows that desktop tab; `url` shows the Browser
/// panel (which makes the thread's tab if it has none) and loads the page in the thread's desktop
/// tab. Either way the tab becomes the agent's current one, so `preview_*` calls without a
/// `tabId` drive it. Never falls back to the server's own browser.
async fn browser_tab(
    cx: &Cx<'_>,
    broker: &dyn PanelsPort,
    caller: &crate::ThreadCaller,
    args: &Args,
) -> ToolResult {
    use conn_preview::relay::{RelayCall, RelayFailure};
    let preview = cx.config().features.preview.as_ref().ok_or_else(|| {
        fail(
            "capability_denied",
            "This server has no browser relay, so it cannot reach desktop browser tabs. Open the browser panel without url or tabId.",
        )
    })?;
    let environment = cx.config().environment_id.as_str();
    let thread = caller.thread_id.as_str();
    let hosted = || preview.desktop_tabs(environment, thread);
    let tab = str_arg(args, "tabId");
    if let Some(tab) = tab
        && !hosted().iter().any(|h| h.tab == tab)
    {
        return Err(ToolError::Message(format!(
            "Tab {tab} is not a desktop browser tab of this thread. Use a desktop tab from preview_status tabs, or pass url."
        )));
    }
    let request = AgentPanelRequest {
        request_id: "pending".into(),
        thread_id: thread.to_owned(),
        panel: AgentPanelKind::Browser,
        tab_id: tab.map(str::to_owned),
        sql: None,
        connection: None,
        run: None,
        mcp_server: None,
        mcp_call: None,
        addon_id: None,
        addon_action: None,
        addon_tool: None,
        addon_args: None,
        target: None,
        focus_window: bool_arg(args, "focusWindow").unwrap_or(true),
    };
    let shown = broker
        .show(request, Duration::from_secs(15))
        .await
        .map_err(|e| ToolError::Message(e.message))?;
    let deadline = tokio::time::Instant::now() + DESKTOP_TAB_WAIT;
    while hosted().is_empty() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    if hosted().is_empty() {
        return Err(ToolError::Message(if preview.desktop_relay_full() {
            format!(
                "The Conn desktop showed the browser panel, but its tab could not register: {}",
                super::preview::relay_full_advice()
            )
        } else {
            "The Conn desktop showed the browser panel, but no desktop tab registered for this thread in time. Retry in a few seconds. If it keeps failing, the desktop may run an older Conn.".into()
        }));
    }
    let (operation, input) = match str_arg(args, "url") {
        Some(url) => ("navigate", json!({ "url": url })),
        None => ("status", json!({})),
    };
    let relayed = preview
        .relay(RelayCall {
            environment_id: environment,
            thread,
            agent: &caller.provider_session_id,
            operation,
            input,
            tab,
            timeout_ms: None,
            update_current_tab: true,
            desktop_default: true,
        })
        .await
        .ok_or_else(|| ToolError::Message("No desktop browser tab serves this thread.".into()))?
        .map_err(|RelayFailure { tag, message }| ToolError::Preview { tag, message })?;
    let tab = relayed
        .value
        .get("tabId")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or(relayed.tab);
    Ok(json!({
        "panel": "browser",
        "shownOn": shown.device_name.unwrap_or_else(|| "Conn desktop".into()),
        "tabId": tab,
    }))
}

pub(super) async fn database_query(cx: &Cx<'_>, args: &Args) -> ToolResult {
    let caller = cx.require_thread("This tool")?;
    cx.writing_caller().await?;
    let broker = cx
        .config()
        .features
        .panels
        .as_deref()
        .ok_or_else(|| fail("capability_denied", "Panel requests are not supported."))?;
    let request = AgentPanelRequest {
        request_id: "pending".into(),
        thread_id: caller.thread_id.clone(),
        panel: AgentPanelKind::Database,
        tab_id: None,
        sql: str_arg(args, "sql").map(str::to_owned),
        connection: str_arg(args, "connection").map(str::to_owned),
        run: Some(true),
        mcp_server: None,
        mcp_call: None,
        addon_id: None,
        addon_action: None,
        addon_tool: None,
        addon_args: None,
        target: None,
        focus_window: bool_arg(args, "focusWindow").unwrap_or(true),
    };
    let shown = broker
        .show(request, PANEL_ACTION_TIMEOUT)
        .await
        .map_err(|e| ToolError::Message(e.message))?;
    let database = shown.database.ok_or_else(||ToolError::Message("The Conn desktop showed the database panel but sent no result. It may run an older Conn.".into()))?;
    let mut result = conn_contract::to_json(&database);
    if let Some(fields) = result.as_object_mut() {
        fields.insert(
            "shownOn".into(),
            json!(shown.device_name.unwrap_or_else(|| "Conn desktop".into())),
        );
    }
    Ok(result)
}

const PANEL_ACTION_TIMEOUT: Duration = Duration::from_secs(90);

pub(super) async fn invoke(cx: &Cx<'_>, name: &str, args: &Args) -> ToolResult {
    let caller = cx.require_thread(name)?;
    cx.writing_caller().await?;
    let mut request = json!({"requestId":"pending","threadId":caller.thread_id,"panel":"mcp","focusWindow":args.get("focusWindow").cloned().unwrap_or(Value::Bool(true))});
    let result_key = if name == "mcp_connect" {
        if args.contains_key("url") == args.contains_key("command") {
            return Err(ToolError::Message("Pass url or command, not both.".into()));
        }
        if args.contains_key("command")
            && (args.contains_key("headers") || args.contains_key("transport"))
        {
            return Err(ToolError::Message(
                "headers and transport apply to url servers only.".into(),
            ));
        }
        if args.contains_key("url") && args.contains_key("env") {
            return Err(ToolError::Message(
                "env applies to command servers only.".into(),
            ));
        }
        let mut server = args.clone();
        server.remove("focusWindow");
        request["mcpServer"] = json!(server);
        "mcp"
    } else {
        let mut call = json!({"tool":args.get("tool"),"arguments":args.get("arguments").cloned().unwrap_or_else(||json!({}))});
        if let Some(server) = args.get("server") {
            call["server"] = server.clone();
        }
        request["mcpCall"] = call;
        "mcpCall"
    };
    let broker = cx
        .config()
        .features
        .panels
        .as_deref()
        .ok_or_else(|| fail("capability_denied", "Panel requests are not supported."))?;
    let response = broker
        .show(
            from_json(request).map_err(super::internal)?,
            PANEL_ACTION_TIMEOUT,
        )
        .await
        .map_err(|e| ToolError::Message(e.message))?;
    let response = conn_contract::to_json(&response);
    let mut result = response.get(result_key).filter(|v|v.is_object()).cloned().ok_or_else(|| ToolError::Message("The Conn desktop showed the MCP panel but sent no result. It may run an older Conn.".into()))?;
    result["shownOn"] = response
        .get("deviceName")
        .cloned()
        .unwrap_or_else(|| json!("Conn desktop"));
    Ok(result)
}

pub(super) async fn files(cx: &Cx<'_>, name: &str, args: &Args) -> ToolResult {
    use conn_contract::source::{FilesAction, SourceLines, workspace_relative};
    let caller = cx.require_thread(name)?;
    cx.writing_caller().await?;
    // A thread in its own folder works there: the folder must still be at its path, and a
    // reveal names a file inside it, never one only the project root holds.
    let folder = bound_folder(&cx.projection(&caller.thread_id).await?["thread"]).await?;
    let broker = cx
        .config()
        .features
        .panels
        .as_ref()
        .ok_or_else(|| fail("capability_denied", "No desktop panel service."))?;
    let action = if name == "files_selection" {
        FilesAction::Selection
    } else {
        let path = str_arg(args, "path")
            .filter(|p| workspace_relative(p))
            .ok_or_else(|| fail("invalid_path", "Use a workspace-relative file path."))?;
        let number = |key: &str| {
            args.get(key)
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())
                .filter(|&n| n > 0)
                .ok_or_else(|| fail("invalid_range", "Use positive, one-based line numbers."))
        };
        let lines = SourceLines {
            start_line: number("startLine")?,
            end_line: number("endLine")?,
        };
        if lines.end_line < lines.start_line {
            return Err(fail("invalid_range", "endLine precedes startLine."));
        }
        let excerpt = str_arg(args, "excerpt")
            .ok_or_else(|| fail("invalid_range", "Supply the exact lines to reveal."))?;
        if let Some(folder) = &folder {
            check_in_folder(folder, path).await?;
        }
        FilesAction::Reveal {
            path: path.to_owned(),
            lines,
            excerpt: excerpt.to_owned(),
        }
    };
    let request = from_json(json!({"requestId":"pending","threadId":caller.thread_id,"panel":"files","focusWindow":false})).map_err(super::internal)?;
    let result = broker
        .show_action(request, Some(action), Duration::from_secs(15))
        .await
        .map_err(|e| fail(e.reason, e.message))?;
    if name == "files_selection" {
        Ok(json!({"selection":result.selection}))
    } else {
        Ok(json!({"shownOn":result.panel.device_name}))
    }
}

pub(super) async fn definition(cx: &Cx<'_>, args: &Args) -> ToolResult {
    let caller = cx.require_thread("files_definition")?;
    let limits = cx.writing_caller().await?;
    if limits.runtime_mode != "full-access" || limits.interaction_mode != "default" {
        return Err(fail(
            "capability_denied",
            "Laravel runs the workspace's PHP and needs a full-access thread.",
        ));
    }
    let files = cx
        .config()
        .files
        .as_ref()
        .ok_or_else(|| fail("unavailable", "Workspace files are unavailable."))?;
    let projection = cx.projection(&caller.thread_id).await?;
    let thread = &projection["thread"];
    // A bound thread reads its own folder and nothing else: no worktree or project root.
    let root = match bound_folder(thread).await? {
        Some(folder) => folder,
        None => {
            let project = super::worktree::project(cx, thread).await?;
            thread["worktreePath"]
                .as_str()
                .or_else(|| project["workspaceRoot"].as_str())
                .map(str::to_owned)
                .ok_or_else(|| fail("unavailable", "Thread has no workspace."))?
        }
    };
    let query = from_json(json!(args)).map_err(super::internal)?;
    let targets = files
        .navigation
        .definition(&root, query, &files.internal)
        .await
        .map_err(|e| fail("definition_unavailable", e))?;
    Ok(json!({"targets":targets}))
}

/// The canonical folder a bound thread works in, checked on disk
/// ([`conn_engine::directory::bound_folder`]); `None` for an unbound thread. A malformed binding
/// or a missing or retargeted folder is refused, with no worktree or project-root fallback.
async fn bound_folder(thread: &Value) -> Result<Option<String>, ToolError> {
    conn_engine::directory::bound_folder(thread)
        .await
        .map_err(|m| fail("folder_unavailable", m))
}

/// `path` (workspace-relative) names a file inside the bound `folder`, after links resolve.
async fn check_in_folder(folder: &str, path: &str) -> Result<(), ToolError> {
    let (folder, path) = (folder.to_owned(), path.to_owned());
    let inside = tokio::task::spawn_blocking(move || {
        let root = std::path::Path::new(&folder);
        std::fs::canonicalize(root.join(&path))
            .is_ok_and(|real| real.starts_with(root) && real.is_file())
    })
    .await
    .unwrap_or(false);
    if inside {
        Ok(())
    } else {
        Err(fail(
            "invalid_path",
            "Use the path of a file inside this thread's folder.",
        ))
    }
}
