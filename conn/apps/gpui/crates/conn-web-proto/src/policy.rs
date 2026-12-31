//! Data-driven page policies, user scripts and console rules.
//!
//! The controller hands the host plain data; the host evaluates it for every request, script
//! injection and console message. Origins are serialized origins (`scheme://host[:port]`) that
//! the host compares exactly as origin tuples, never by prefix or substring, as
//! `conn-panel-browser`'s two-origin panel policy does today.

use serde::{Deserialize, Serialize};

/// Everything the host enforces for one page.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PagePolicy {
    /// What the page may load. `None` admits every request, as an ordinary Browser tab does.
    pub network: Option<NetworkPolicy>,
    /// What happens to new windows.
    pub popups: PopupPolicy,
    /// What happens to downloads.
    pub downloads: DownloadPolicy,
    /// Answers to permission prompts.
    pub permissions: PermissionPolicy,
    /// Scripts injected into matching documents.
    pub scripts: Vec<UserScript>,
    /// Which console messages reach the controller.
    pub console: Vec<ConsoleRule>,
    /// Whether the page may show its context menu.
    pub context_menu: bool,
}

/// What a page may load.
///
/// Chromium fixes a page's request hooks when the page is made, so a page keeps the mode it was
/// created with: `SetPolicy` may replace a rule policy's rules, but never gives a page a network
/// policy, takes one away, switches between modes, or changes a panel's origins.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum NetworkPolicy {
    /// An ordered rule list the controller writes.
    Rules(RuleNetworkPolicy),
    /// A web panel's isolation, derived by the host from two origins (see [`PanelNetworkPolicy`]).
    Panel(PanelNetworkPolicy),
}

/// A web panel's network isolation. The host validates and normalizes both origins and derives
/// the whole policy itself: which navigations, subframes, subresources, fetches, WebSockets and
/// redirects the page may make, and the Content-Security-Policy that holds what its request
/// hooks cannot see.
///
/// A panel page lives in a [`crate::ProfileSelector::Ephemeral`] profile of its own or in a
/// [`crate::ProfileSelector::Persistent`] profile that only panel pages use. Panel pages that
/// share a persistent profile are all mounted at one origin (or not mounted yet), and each may
/// hold a bridge of its own; a page served by its bridge (`mounted_origin == bridge_origin`)
/// shares its profile only with pages of exactly its policy. The profile's service and shared
/// workers reach the mounted origin only, never a bridge.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanelNetworkPolicy {
    /// The origin the panel is mounted at: `https` on any host, or `http` on `localhost`,
    /// `127.0.0.1` or `[::1]` only. No userinfo. `None` while the panel is not mounted yet: the
    /// page may then hold only `about:blank`/`about:srcdoc` documents, `data:` subresources and
    /// the bridge. `SetPolicy` may mount it once (`None` to a valid origin, same bridge), never
    /// unmount or move it.
    pub mounted_origin: Option<String>,
    /// The loopback `http` origin of the panel's desktop bridge, when the page may use it.
    pub bridge_origin: Option<String>,
}

/// What a page may load, as an ordered rule list. The first rule whose origin and kind match
/// decides; with none matching, `default` does.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleNetworkPolicy {
    /// Rules in priority order.
    pub rules: Vec<NetworkRule>,
    /// The verdict when no rule matches.
    pub default: Verdict,
    /// A Content-Security-Policy the host adds to each HTML document, for requests the request
    /// hooks cannot see (WebSocket handshakes above all).
    pub content_security_policy: Option<String>,
}

/// One network rule.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkRule {
    /// The exact serialized origin the rule matches.
    pub origin: String,
    /// The request kinds it matches; empty matches every kind.
    pub kinds: Vec<RequestKind>,
    /// What happens to a matching request.
    pub verdict: Verdict,
}

/// Allow or block.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// The request proceeds.
    Allow,
    /// The request is cancelled before it leaves.
    Block,
}

/// A request as the host's request hooks classify it (`conn_web::RequestKind`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestKind {
    /// A main-frame navigation.
    Navigation,
    /// A subframe document.
    Subframe,
    /// A script, style, image, font, media or other subresource.
    Subresource,
    /// `fetch`, `XMLHttpRequest`, `EventSource` or a beacon.
    Fetch,
    /// A WebSocket handshake.
    WebSocket,
    /// A new window.
    Popup,
}

/// What happens to a new window the page opens.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PopupPolicy {
    /// The window never opens.
    #[default]
    Deny,
    /// The host reports it to the controller as a new-tab request.
    RequestTab,
}

/// What happens to a download.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadPolicy {
    /// The download is cancelled.
    #[default]
    Deny,
    /// The host asks the controller where to save it.
    AskController,
}

/// Standing answers to permission prompts. A kind not listed is denied.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionPolicy {
    /// Permissions granted without asking.
    pub granted: Vec<PermissionKind>,
}

/// A permission a page can ask for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionKind {
    /// Clipboard read.
    ClipboardRead,
    /// Clipboard write.
    ClipboardWrite,
    /// Notifications.
    Notifications,
    /// Camera.
    Camera,
    /// Microphone.
    Microphone,
    /// Geolocation.
    Geolocation,
}

/// A script the host injects into matching documents.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserScript {
    /// Stable id; installing a script with the same id replaces it.
    pub id: String,
    /// The script source.
    pub source: String,
    /// When it runs.
    pub run_at: ScriptRunAt,
    /// Which JavaScript world it runs in.
    pub world: ScriptWorld,
    /// Exact serialized origins it runs in. Empty runs it nowhere.
    pub origins: Vec<String>,
    /// Whether it runs in subframes of a matching origin too.
    pub all_frames: bool,
}

/// A document-start script that receives a fresh random token in every matching document.
///
/// When a document that `origins` matches starts, the host mints a token, replaces
/// the first occurrence of `placeholder` in `source` with it (as a JSON string literal, quotes
/// included), injects the result before any page script, and sends the token to the controller
/// alone as `DocumentToken`. A console bridge can then admit only messages that carry the
/// current token, matched with an ordinary [`ConsoleRule::message_contains`] substring rule.
/// Tokens are per document: the host forgets them when the next document commits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptTokenTemplate {
    /// Stable id; registering a template with the same id replaces it.
    pub id: String,
    /// The script source, containing `placeholder` exactly once.
    pub source: String,
    /// The text the token replaces, quotes included (such as `"__CONN_TOKEN__"`).
    pub placeholder: String,
    /// Which JavaScript world it runs in.
    pub world: ScriptWorld,
    /// Which documents it runs in.
    pub origins: ScriptOrigins,
    /// Whether it runs in subframes of a matching origin too. An [`ScriptOrigins::AnyHttps`]
    /// template runs in main frames only, so the host refuses it with `true`.
    pub all_frames: bool,
}

/// Which documents a [`ScriptTokenTemplate`] runs in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScriptOrigins {
    /// Documents whose serialized origin is exactly one of these. The host refuses an empty
    /// list.
    Exact {
        /// Serialized origins (`scheme://host[:port]`).
        origins: Vec<String>,
    },
    /// Every main-frame document whose own URL has the scheme `https`, no userinfo and a host:
    /// a tuple origin. A `blob:https://...`, `data:`, `about:` or `http:` document never
    /// matches, whatever it inherits.
    AnyHttps,
}

/// When a user script runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScriptRunAt {
    /// Before any page script.
    DocumentStart,
    /// After the document is parsed. The host runs no such script yet.
    DocumentEnd,
}

/// A JavaScript world.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScriptWorld {
    /// The page's own world.
    Main,
    /// A named isolated world the page cannot see.
    Isolated {
        /// The world's name.
        name: String,
    },
}

/// A console filter. The first matching rule decides; with none matching, the message is dropped.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsoleRule {
    /// Levels it matches; empty matches every level.
    pub levels: Vec<ConsoleLevel>,
    /// Exact serialized origin it matches; `None` matches every origin.
    pub origin: Option<String>,
    /// Substring the message must contain, if any.
    pub message_contains: Option<String>,
    /// What happens to a matching message.
    pub action: ConsoleAction,
}

/// A console message level.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConsoleLevel {
    /// `console.debug`.
    Debug,
    /// `console.log` / `console.info`.
    Info,
    /// `console.warn`.
    Warning,
    /// `console.error` and uncaught exceptions.
    Error,
}

/// What happens to a matching console message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConsoleAction {
    /// Sent to the controller and observers.
    Forward,
    /// Sent without its message text.
    ForwardRedacted,
    /// Not sent.
    Drop,
}
