//! Locations in the thread's workspace. Lines are one-based and inclusive.
use serde::{Deserialize, Serialize};
use std::ops::Range;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SourceLines {
    pub start_line: usize,
    pub end_line: usize,
}

impl SourceLines {
    pub fn bytes(self, text: &str) -> Option<Range<usize>> {
        if self.start_line == 0 || self.end_line < self.start_line {
            return None;
        }
        let mut offset = 0;
        let mut start = None;
        for (index, line) in text.split('\n').enumerate() {
            let number = index + 1;
            if number == self.start_line {
                start = Some(offset);
            }
            if number == self.end_line {
                return Some(start?..offset + line.trim_end_matches('\r').len());
            }
            offset += line.len() + 1;
        }
        None
    }

    pub fn from_selection(text: &str, bytes: Range<usize>) -> Option<Self> {
        let prefix = text.get(..bytes.start)?;
        let selected = text.get(bytes)?;
        if selected.is_empty() {
            return None;
        }
        let start_line = 1 + prefix.bytes().filter(|&b| b == b'\n').count();
        let end_line = start_line
            + selected
                .strip_suffix('\n')
                .unwrap_or(selected)
                .bytes()
                .filter(|&b| b == b'\n')
                .count();
        Some(Self {
            start_line,
            end_line,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SourceSelection {
    pub path: String,
    #[serde(flatten)]
    pub lines: SourceLines,
    pub text: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_round_trips_unicode_and_crlf_without_selecting_the_next_line() {
        let text = "first\r\né🦀\r\nlast\n";
        let start = text.find('é').unwrap();
        let end = text.find("last").unwrap();
        let lines = SourceLines::from_selection(text, start..end).unwrap();
        assert_eq!(
            lines,
            SourceLines {
                start_line: 2,
                end_line: 2
            }
        );
        assert_eq!(&text[lines.bytes(text).unwrap()], "é🦀");
        assert!(
            SourceLines {
                start_line: 4,
                end_line: 5
            }
            .bytes(text)
            .is_none()
        );
    }

    #[test]
    fn addon_panel_request_and_response_round_trip_and_stay_backwards_compatible() {
        let req: crate::AgentPanelRequest = crate::from_json(serde_json::json!({
            "requestId": "req-1",
            "threadId": "thread-1",
            "panel": "addon",
            "addonId": "api",
            "addonAction": "call_tool",
            "addonTool": "api_request",
            "addonArgs": { "url": "http://127.0.0.1:8080/health", "method": "GET" },
            "focusWindow": true
        }))
        .unwrap();
        assert_eq!(req.panel, crate::AgentPanelKind::Addon);
        assert_eq!(req.addon_id.as_deref(), Some("api"));
        assert_eq!(req.addon_action.as_deref(), Some("call_tool"));
        assert_eq!(req.addon_tool.as_deref(), Some("api_request"));
        assert_eq!(
            req.addon_args,
            Some(serde_json::json!({ "url": "http://127.0.0.1:8080/health", "method": "GET" }))
        );
        let serialized_req = crate::to_json(&req);
        assert_eq!(serialized_req["panel"], "addon");
        assert_eq!(serialized_req["addonId"], "api");
        assert_eq!(serialized_req["addonAction"], "call_tool");

        // Legacy requests omit addon fields cleanly.
        let legacy: crate::AgentPanelRequest = crate::from_json(serde_json::json!({
            "requestId": "req-0",
            "threadId": "thread-1",
            "panel": "files",
            "focusWindow": false
        }))
        .unwrap();
        assert_eq!(legacy.addon_id, None);
        assert_eq!(legacy.addon_action, None);
        let serialized_legacy = crate::to_json(&legacy);
        assert!(serialized_legacy.get("addonId").is_none());

        let resp: crate::AgentPanelResponse = crate::from_json(serde_json::json!({
            "requestId": "req-1",
            "ok": true,
            "deviceName": "Mac",
            "addonResult": { "status": 200, "ok": true }
        }))
        .unwrap();
        assert_eq!(
            resp.addon_result,
            Some(serde_json::json!({ "status": 200, "ok": true }))
        );
        let legacy_resp: crate::AgentPanelResponse = crate::from_json(serde_json::json!({
            "requestId": "req-0",
            "ok": true
        }))
        .unwrap();
        assert_eq!(legacy_resp.addon_result, None);
        assert!(crate::to_json(&legacy_resp).get("addonResult").is_none());
    }

    #[test]
    fn panel_group_frames_round_trip_and_stay_backwards_compatible() {
        use serde_json::{Value, json};

        fn round_trips<T>(json: &Value)
        where
            T: serde::Serialize + serde::de::DeserializeOwned,
        {
            let read: T = crate::from_json(json.clone()).unwrap();
            assert_eq!(crate::to_json(&read), *json);
        }
        fn with(base: &Value, key: &str, value: &Value) -> Value {
            let mut frame = base.clone();
            frame[key] = value.clone();
            frame
        }

        let request = json!({"requestId":"r","threadId":"t","panel":"addon","focusWindow":true});
        for action in [
            json!({"kind":"list"}),
            json!({"kind":"open","window":{"kind":"new"},"panel":{"kind":"browser"}}),
            json!({"kind":"open","window":{"kind":"new"},"panel":{"kind":"browser","url":"https://example.test"}}),
            json!({"kind":"open","window":{"kind":"group","id":"group-1"},"panel":{"kind":"database"}}),
            json!({"kind":"open","window":{"kind":"new"},"panel":{"kind":"mcp"}}),
            json!({"kind":"open","window":{"kind":"new"},"panel":{"kind":"devices"}}),
            json!({"kind":"open","window":{"kind":"new"},"panel":{"kind":"addon","addonId":"orbit"}}),
            json!({"kind":"show","id":"tab-1"}),
            json!({"kind":"listTools","id":"panel-1"}),
            json!({"kind":"callTool","id":"panel-1","tool":"go","arguments":{"deep":[null,1.5,{"a":"b"}]}}),
            json!({"kind":"close","id":"group-1"}),
        ] {
            let frame = with(&request, "groupAction", &action);
            round_trips::<PanelRequestFrame>(&frame);
            // An older desktop reads the request without its action, which is why it gets none.
            let old: DesktopPanelRequest = crate::from_json(frame).unwrap();
            assert_eq!(crate::to_json(&old), request);
        }

        let panel = json!({"id":"panel-1","kind":"addon","addonId":"orbit","title":"Mission Control","active":true});
        let response = json!({"requestId":"r","ok":true,"deviceName":"studio"});
        for answer in [
            json!({"kind":"listed","tabs":[{"id":"tab-1","kind":"files","title":"Files","active":false}],"groups":[
                {"id":"group-1","display":"Studio Display","panels":[panel]},
                {"id":"group-2","panels":[]},
            ]}),
            json!({"kind":"opened","panelId":"panel-1","groupId":"group-1"}),
            json!({"kind":"shown"}),
            json!({"kind":"tools","panel":{"kind":"addon","title":"Mission Control","needsProject":false,"tools":[
                {"name":"go","description":"Goes","inputSchema":{"type":"object"}},
            ]}}),
            json!({"kind":"called","result":null}),
            json!({"kind":"called","result":{"rows":[1,2]}}),
            json!({"kind":"closed","windowClosed":true}),
            json!({"kind":"unknownId"}),
        ] {
            let frame = with(&response, "groupAnswer", &answer);
            round_trips::<PanelResponseFrame>(&frame);
            let old: DesktopPanelResponse = crate::from_json(frame).unwrap();
            assert_eq!(crate::to_json(&old), response);
        }

        // Without the new fields a frame is the type it wraps, in both directions.
        let requests = [
            request.clone(),
            json!({"requestId":"r","threadId":"t","panel":"files","focusWindow":false,"filesAction":{"kind":"selection"}}),
            json!({"requestId":"r","threadId":"t","panel":"addon","focusWindow":true,"addonAction":"call_tool","addonArgs":{"n":null}}),
        ];
        for json in &requests {
            let wrapped: DesktopPanelRequest = crate::from_json(json.clone()).unwrap();
            let frame = PanelRequestFrame::from(wrapped.clone());
            assert_eq!(
                serde_json::to_string(&frame).unwrap(),
                serde_json::to_string(&wrapped).unwrap()
            );
            assert_eq!(
                crate::from_json::<PanelRequestFrame>(json.clone()).unwrap(),
                frame
            );
        }
        for json in [
            response.clone(),
            json!({"requestId":"r","ok":false,"error":"No."}),
            json!({"requestId":"r","ok":true,"selection":{"path":"a.php","startLine":1,"endLine":2,"text":"x"}}),
            json!({"requestId":"r","ok":true,"addonResult":null}),
        ] {
            let wrapped: DesktopPanelResponse = crate::from_json(json.clone()).unwrap();
            assert_eq!(
                serde_json::to_string(&PanelResponseFrame::from(wrapped.clone())).unwrap(),
                serde_json::to_string(&wrapped).unwrap()
            );
            let frame: PanelResponseFrame = crate::from_json(json).unwrap();
            assert_eq!(frame.group_answer, None);
            assert_eq!(crate::to_json(&frame), crate::to_json(&wrapped));
        }
        for json in [
            json!({}),
            json!({"deviceName":"studio","filesThread":"t","filesOnly":true,"hostsAgentTabs":true}),
        ] {
            let frame: PanelSubscriptionFrame = crate::from_json(json.clone()).unwrap();
            assert!(!frame.hosts_panel_groups, "an absent flag is false");
            assert_eq!(crate::to_json(&frame), json);
            assert_eq!(
                serde_json::to_string(&frame).unwrap(),
                serde_json::to_string(&frame.subscription).unwrap()
            );
            let flagged = with(&json, "hostsPanelGroups", &json!(true));
            round_trips::<PanelSubscriptionFrame>(&flagged);
            let old: DesktopPanelSubscription = crate::from_json(flagged).unwrap();
            assert_eq!(old, frame.subscription);
        }

        // An action or answer this version does not know is an error, never another one.
        for unknown in [
            json!({"kind":"move","id":"panel-1"}),
            json!({"id":"panel-1"}),
            json!({"kind":"open","window":{"kind":"display"},"panel":{"kind":"mcp"}}),
            json!({"kind":"open","window":{"kind":"new"},"panel":{"kind":"terminal"}}),
            json!({"kind":"open","window":{"kind":"new"},"panel":{"kind":"addon"}}),
        ] {
            let frame = with(&request, "groupAction", &unknown);
            assert!(
                crate::from_json::<PanelRequestFrame>(frame).is_err(),
                "{unknown}"
            );
        }
        let frame = with(&response, "groupAnswer", &json!({"kind":"moved"}));
        assert!(crate::from_json::<PanelResponseFrame>(frame).is_err());
    }

    #[test]
    fn only_the_desktops_prefixes_name_open_panels() {
        for (id, kind) in [
            ("tab-1", Some(PanelIdKind::Tab)),
            ("group-1", Some(PanelIdKind::Group)),
            ("panel-1", Some(PanelIdKind::Panel)),
            ("api-addon", None),
            ("tab", None),
            ("my-panel-1", None),
        ] {
            assert_eq!(PanelIdKind::of(id), kind, "{id}");
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum FilesAction {
    Selection,
    Reveal {
        path: String,
        #[serde(flatten)]
        lines: SourceLines,
        excerpt: String,
    },
}

/// Native extensions to the shared panel frames. Older clients subscribe without a files thread.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DesktopPanelRequest {
    #[serde(flatten)]
    pub panel: crate::AgentPanelRequest,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files_action: Option<FilesAction>,
}

impl std::ops::Deref for DesktopPanelRequest {
    type Target = crate::AgentPanelRequest;
    fn deref(&self) -> &Self::Target {
        &self.panel
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopPanelResponse {
    #[serde(flatten)]
    pub panel: crate::AgentPanelResponse,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selection: Option<SourceSelection>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DesktopPanelSubscription {
    #[serde(flatten)]
    pub panel: crate::AgentPanelSubscribeInput,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files_thread: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub files_only: bool,
    /// Conn extension to upstream's subscription: the desktop hosts agent browser tabs and registers
    /// them (`preview.desktopRegister`), so a Browser panel request leads to a tab. Only the
    /// GPUI host sends it; the Electron desktop does not, and an absent flag means `false`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hosts_agent_tabs: bool,
}

/// What an id that a desktop made for an open panel names. The desktop makes the ids, each unique
/// across Macs, and the server only reads the prefix. No add-on id may start with one of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanelIdKind {
    /// `tab-…`: one tab of one thread, on one Mac.
    Tab,
    /// `group-…`: a group of panels in a window of its own.
    Group,
    /// `panel-…`: one panel of a group.
    Panel,
}

impl PanelIdKind {
    /// `None` for any other id, such as an add-on's.
    #[must_use]
    pub fn of(id: &str) -> Option<Self> {
        [
            ("tab-", Self::Tab),
            ("group-", Self::Group),
            ("panel-", Self::Panel),
        ]
        .into_iter()
        .find_map(|(prefix, kind)| id.starts_with(prefix).then_some(kind))
    }
}

/// [`DesktopPanelRequest`] with the action on tabs and windows that only a desktop that sent
/// [`PanelSubscriptionFrame::hosts_panel_groups`] gets. Without one it is the request it wraps.
///
/// With an action, `threadId` is the calling thread, whose tabs the action may list and address,
/// and the action says the rest: `panel` repeats the kind of [`PanelGroupAction::Open`] and is
/// `addon` for every other action.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PanelRequestFrame {
    #[serde(flatten)]
    pub request: DesktopPanelRequest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_action: Option<PanelGroupAction>,
}

impl From<DesktopPanelRequest> for PanelRequestFrame {
    fn from(request: DesktopPanelRequest) -> Self {
        Self {
            request,
            group_action: None,
        }
    }
}

impl std::ops::Deref for PanelRequestFrame {
    type Target = DesktopPanelRequest;
    fn deref(&self) -> &Self::Target {
        &self.request
    }
}

/// What a thread asks of the panels that are open on a Mac.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum PanelGroupAction {
    /// The calling thread's tabs, and every group. Answered with [`PanelGroupAnswer::Listed`].
    List,
    /// A new panel in a window. Answered with [`PanelGroupAnswer::Opened`].
    Open {
        window: PanelWindow,
        panel: WindowPanelKind,
    },
    /// Shows a tab or a group's panel. Answered with [`PanelGroupAnswer::Shown`].
    Show { id: String },
    /// Answered with [`PanelGroupAnswer::Tools`].
    ListTools { id: String },
    /// Answered with [`PanelGroupAnswer::Called`].
    CallTool {
        id: String,
        tool: String,
        arguments: serde_json::Map<String, serde_json::Value>,
    },
    /// Closes a tab, a group's panel, or a whole group with its window. Answered with
    /// [`PanelGroupAnswer::Closed`].
    Close { id: String },
}

impl PanelGroupAction {
    /// The tab, panel or group the action needs to exist.
    #[must_use]
    pub fn target(&self) -> Option<&str> {
        match self {
            Self::List
            | Self::Open {
                window: PanelWindow::New,
                ..
            } => None,
            Self::Open {
                window: PanelWindow::Group { id },
                ..
            }
            | Self::Show { id }
            | Self::ListTools { id }
            | Self::CallTool { id, .. }
            | Self::Close { id } => Some(id),
        }
    }
}

/// Where [`PanelGroupAction::Open`] puts the panel.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum PanelWindow {
    /// A new group in a window of its own.
    New,
    /// The group with this id.
    Group { id: String },
}

/// The panels that work without a thread, so a window can hold them.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum WindowPanelKind {
    Browser {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
    },
    Database,
    Mcp,
    Devices,
    Addon {
        addon_id: String,
    },
}

/// [`DesktopPanelResponse`] with the answer to a [`PanelGroupAction`]. A desktop that carried the
/// action out says `ok` with its answer. One that has the panel but refuses says why in `error`,
/// without an answer.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PanelResponseFrame {
    #[serde(flatten)]
    pub response: DesktopPanelResponse,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_answer: Option<PanelGroupAnswer>,
}

impl From<DesktopPanelResponse> for PanelResponseFrame {
    fn from(response: DesktopPanelResponse) -> Self {
        Self {
            response,
            group_answer: None,
        }
    }
}

/// A desktop's answer to a [`PanelGroupAction`].
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum PanelGroupAnswer {
    Listed {
        /// The calling thread's tabs on this Mac.
        tabs: Vec<OpenPanel>,
        groups: Vec<OpenPanelGroup>,
    },
    Opened {
        panel_id: String,
        group_id: String,
    },
    Shown,
    Tools {
        panel: PanelTools,
    },
    Called {
        #[serde(default)]
        result: serde_json::Value,
    },
    Closed {
        /// The group's window closed too, as it was its last panel or the whole group.
        #[serde(default)]
        window_closed: bool,
    },
    /// This Mac has nothing with that id in the calling thread or a group, so it did nothing.
    /// Another Mac may have it. Sent with `ok: false`.
    UnknownId,
}

/// One tab of the calling thread, or one panel of a group.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OpenPanel {
    pub id: String,
    /// As `panel_open` names it where it can open one. Text, so that a server can list the kinds
    /// of a newer desktop.
    pub kind: String,
    /// The add-on that a panel of kind `addon` shows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub addon_id: Option<String>,
    pub title: String,
    /// It is the one that shows in its group or thread.
    pub active: bool,
}

/// A group of panels in a window of its own. It belongs to no thread.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OpenPanelGroup {
    pub id: String,
    /// The number of the display the window is on, as macOS orders them, when known. Text, so that
    /// a server can pass on what another desktop says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<String>,
    pub panels: Vec<OpenPanel>,
}

/// The tools of one open panel.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PanelTools {
    /// As [`OpenPanel::kind`].
    pub kind: String,
    pub title: String,
    #[serde(default)]
    pub needs_project: bool,
    pub tools: Vec<PanelTool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PanelTool {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub input_schema: serde_json::Map<String, serde_json::Value>,
}

/// [`DesktopPanelSubscription`] with whether the desktop answers a [`PanelGroupAction`].
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PanelSubscriptionFrame {
    #[serde(flatten)]
    pub subscription: DesktopPanelSubscription,
    /// An older desktop leaves it out and is never sent an action: it would read the request
    /// without it and open a tab in the thread.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hosts_panel_groups: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceLocation {
    pub path: String,
    pub lines: Option<SourceLines>,
}

pub fn workspace_relative(path: &str) -> bool {
    !path.is_empty()
        && path != "~"
        && !path.starts_with("~/")
        && !path.contains(['\0', '\\'])
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

/// One-based line and UTF-16 column in a workspace-relative PHP file.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DefinitionQuery {
    pub path: String,
    pub line: u32,
    pub column: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_line: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DefinitionRequest {
    pub thread_id: String,
    #[serde(flatten)]
    pub query: DefinitionQuery,
    /// The full commit SHA the thread's checkout must have as `HEAD`. When set, Conn Server
    /// checks `HEAD` before any lookup and answers with [`VerifiedDefinitions`]; when it is
    /// omitted, Conn Server answers with the bare target list, as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_head_sha: Option<String>,
}

/// Conn Server's answer to a [`DefinitionRequest`] that named `expectedHeadSha`.
///
/// `verified_head_sha` holds the checked `HEAD` only when it matched before and after the
/// lookup. Otherwise `targets` is empty and `verified_head_sha` is `None`; a mismatch found
/// before the lookup means no lookup ran.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifiedDefinitions {
    #[serde(default)]
    pub targets: Vec<DefinitionTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_head_sha: Option<String>,
}

/// Either answer shape of `POST /api/files/definition`. A Conn Server that predates
/// `expectedHeadSha` ignores it and sends [`DefinitionResponse::Targets`], which carries no
/// verification.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DefinitionResponse {
    Targets(Vec<DefinitionTarget>),
    Verified(VerifiedDefinitions),
}

impl DefinitionResponse {
    /// The targets, kept only when Conn Server attested exactly `expected_head_sha`. With no
    /// expectation every target is kept. Hex case is ignored.
    pub fn into_targets(self, expected_head_sha: Option<&str>) -> Vec<DefinitionTarget> {
        let (targets, verified) = match self {
            Self::Targets(targets) => (targets, None),
            Self::Verified(answer) => (answer.targets, answer.verified_head_sha),
        };
        match expected_head_sha {
            None => targets,
            Some(expected) if verified.is_some_and(|v| v.eq_ignore_ascii_case(expected)) => targets,
            Some(_) => Vec::new(),
        }
    }
}

/// A full 40- (SHA-1) or 64-character (SHA-256) hexadecimal commit hash.
pub fn full_commit_sha(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|b| b.is_ascii_hexdigit())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreparePhpNavigation {
    pub thread_id: String,
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DefinitionTarget {
    pub path: String,
    #[serde(flatten)]
    pub lines: SourceLines,
}
