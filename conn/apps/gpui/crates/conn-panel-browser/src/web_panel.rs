//! Lazy offscreen CEF host for web-based right-panel apps (`apps/gpui/panels/*` and add-ons).
//!
//! Composes [`IsolatedSurface`] to share all offscreen CEF painting, resize/DPI, mouse/scroll,
//! keyboard/clipboard, Annotator DOM hit-testing, and `run_js` machinery without duplicating
//! `BrowserView` wiring. Owns an authenticated [`WebBridge`] loopback server (which also serves
//! offline add-on static assets) and pushes theme tokens + active thread/project context live via
//! `window.__connPanel` without reloading the page.

#[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::fmt;
#[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

#[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
use conn_panel_web_toolbar::{WebToolbar, WebToolbarEvent};
use conn_preview_driver::{Cdp, PagePolicy};
use conn_state::BrowserTabId;
use conn_theme::{Appearance, Rgba, Tokens};
#[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
use gpui_kit::component::v_flex;
use gpui_kit::{
    AppContext as _, Context, Entity, EventEmitter, IntoElement, ParentElement, Render, Styled,
    Subscription, Window, div,
};
use serde::Serialize;
use serde_json::{Map, Value, json};
use tokio::sync::oneshot;

use super::addons::{PanelAddon, PanelAddonTool};
use super::web_bridge::{CAPABILITY_API_SEND, StaticAddonRoot, WebBridge, WebBridgeConfig};
use crate::isolated_surface::{IsolatedSurface, SurfaceEvent};
use crate::preview_host::{BrowserHandle, PageFacts};

/// Default timeout for a live `window.__connPanel.handleToolCall(tool, args)` evaluation.
pub const TOOL_CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum time to wait for a newly mounted web panel's initial `PageLoaded` before failing a
/// queued `invoke_tool` call.
const PAGE_LOAD_WAIT_TIMEOUT: Duration = Duration::from_secs(12);

/// Maximum time `panel_list_tools(panelId)` waits for an unmounted WebMCP panel to boot and
/// register its live tools.
pub const WEBMCP_LIST_WAIT_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum number of live WebMCP tools accepted from one web panel document.
const MAX_WEBMCP_TOOLS: usize = 64;

/// Maximum serialized UTF-8 byte size of a single WebMCP tool catalog payload emitted over the
/// console channel.
const MAX_WEBMCP_CATALOG_BYTES: usize = 64 * 1024;

/// Maximum character length of a WebMCP tool name (matches `panel_call_tool` schema).
const MAX_WEBMCP_TOOL_NAME_LEN: usize = 128;

/// Known MCP tool annotation keys accepted from untrusted panel pages.
const ALLOWED_WEBMCP_ANNOTATION_KEYS: &[&str] = &[
    "readOnlyHint",
    "destructiveHint",
    "idempotentHint",
    "openWorldHint",
    "title",
];

/// Configuration for launching a [`WebPanelHost`].
#[derive(Clone, Debug)]
pub struct WebPanelConfig {
    /// Stable panel identifier (e.g. `"api"` or an add-on's `manifest.id`).
    pub id: String,
    /// Human-readable surface label for accessibility and Annotator surfaces.
    pub label: String,
    /// Active profile or loopback URL. When `None`,
    /// `static_root` is served via this host's loopback [`WebBridge`].
    pub external_url: Option<String>,
    /// An explicit preview route overrides the panel's canonical source.
    pub is_preview_route: bool,
    /// Optional local static directory served under `/panels/<id>/...` on [`WebBridge`].
    pub static_root: Option<StaticAddonRoot>,
    /// Bridge capabilities granted to this web panel (e.g. `["api.send"]`).
    pub capabilities: Vec<String>,
    /// Origins named by this panel's registration (e.g. a profile row's `url` and `dev.url`, never
    /// its `previewUrl` route override). When empty, [`Self::effective_capabilities`] falls back
    /// to `external_url`'s origin (or loopback when served from `static_root`).
    pub registered_origins: HashSet<String>,
    /// This panel's saved-requests file, keyed by its registration id. The host sets it from the
    /// registration's bridge grant (never from a manifest path); the bridge drops it without one.
    pub requests_store: Option<std::path::PathBuf>,
    /// The Orbit Project and Instance route this panel's profile registration binds. With the
    /// bridge switch at the registered origin it enables the desktop Nodes relay for that route
    /// only. The host sets it from the registration, never from a manifest file or the page.
    pub orbit_route: Option<super::addons::OrbitRoute>,
}

impl WebPanelConfig {
    /// Configuration for a discovered `conn-panel.json` add-on or dynamic Orbit panel.
    #[must_use]
    pub fn for_addon(addon: &PanelAddon) -> Self {
        let static_root = match (&addon.root_dir, &addon.entry_rel_path) {
            (Some(root_dir), Some(entry_rel_path)) => Some(StaticAddonRoot {
                root_dir: root_dir.clone(),
                entry_rel_path: entry_rel_path.clone(),
            }),
            _ => None,
        };
        Self {
            id: addon.manifest.id.clone(),
            label: addon.manifest.name.clone(),
            external_url: addon.external_url(),
            is_preview_route: addon.preview_url().is_some(),
            static_root,
            capabilities: addon.bridge_capabilities(),
            registered_origins: addon.registered_origins(),
            requests_store: trusted_requests_store(addon),
            orbit_route: addon
                .manifest
                .orbit_route
                .filter(|_| addon.synced && addon.placeholder.is_none()),
        }
    }

    fn origin_is_registered(&self, base_url: &str) -> bool {
        if !super::addons::is_valid_panel_url(base_url) {
            return false;
        }
        let Some(origin) = super::addons::origin_of_url(base_url) else {
            return false;
        };
        if !self.registered_origins.is_empty() {
            return self.registered_origins.contains(&origin);
        }
        match self.external_url.as_deref() {
            None => super::addons::is_loopback_url(base_url),
            Some(external) => {
                super::addons::is_valid_panel_url(external)
                    && super::addons::origin_of_url(external).as_deref() == Some(origin.as_str())
            }
        }
    }

    /// The bridge switch (`{"api.send"}`) when `base_url` is at a registered origin (a profile
    /// row's `url` or `dev.url`, a local manifest's configured `url`, or the bridge's loopback
    /// origin for a static panel) and the registration enables it; empty otherwise.
    ///
    /// One switch grants the whole bridge: requests from the Mac, the allowed Conn calls, the
    /// events streams, host actions and MCP. No panel id and no install location takes part.
    /// Other capability strings, including the older `conn.*` and `mcp.*` names, grant nothing.
    #[must_use]
    pub fn effective_capabilities(&self, base_url: &str) -> HashSet<String> {
        if !self.origin_is_registered(base_url) {
            return HashSet::new();
        }
        self.switch()
    }

    /// `{"api.send"}` when the registration declares it, wherever the panel is mounted.
    fn switch(&self) -> HashSet<String> {
        self.capabilities
            .iter()
            .filter(|cap| *cap == CAPABILITY_API_SEND)
            .cloned()
            .collect()
    }

    /// True when this panel needs a local loopback [`WebBridge`] started (either to serve local
    /// static `entry` files or to expose granted capabilities to a registered origin).
    #[must_use]
    pub fn needs_bridge(&self) -> bool {
        match &self.external_url {
            None => self.static_root.is_some() || !self.switch().is_empty(),
            Some(external) => !self.effective_capabilities(external).is_empty(),
        }
    }

    /// The exact origin of a remote (non-loopback) panel that may hold bridge credentials.
    /// Credentials reach only documents of this origin; `None` for bundled and loopback panels.
    #[must_use]
    pub fn remote_bridge_origin(&self) -> Option<String> {
        let external = self.external_url.as_deref()?;
        if super::addons::is_loopback_url(external)
            || self.effective_capabilities(external).is_empty()
        {
            return None;
        }
        super::addons::origin_of_url(external)
    }

    /// The one origin whose documents may receive the bridge credentials: the registered remote
    /// origin, the registered loopback dev origin (scheme, host and port), or the bridge's own
    /// origin for bundled files. A navigation, route override, or redirect anywhere else gets
    /// nothing.
    #[must_use]
    pub fn credential_origin(&self, bridge_url: Option<&str>) -> Option<String> {
        match self.external_url.as_deref() {
            Some(external) if super::addons::is_loopback_url(external) => {
                (!self.effective_capabilities(external).is_empty())
                    .then(|| super::addons::origin_of_url(external))
                    .flatten()
            }
            Some(_) => self.remote_bridge_origin(),
            None => bridge_url.and_then(super::addons::origin_of_url),
        }
    }

    /// The bridge setup for this panel. A remote panel gets no static root, so its origin
    /// cannot read the add-on directory through the bridge.
    #[must_use]
    pub fn bridge_config(&self) -> WebBridgeConfig {
        let mut static_roots = HashMap::new();
        let remote = self
            .external_url
            .as_deref()
            .is_some_and(|url| !super::addons::is_loopback_url(url));
        if !remote && let Some(root) = self.static_root.clone() {
            static_roots.insert(self.id.clone(), root);
        }
        let capabilities = match &self.external_url {
            None => self.switch(),
            Some(external) => self.effective_capabilities(external),
        };
        // Saved requests reach only a panel that holds the bridge at its registered origin; the
        // bridge serves them to that origin alone (`requests_origin`).
        let requests_store = self
            .requests_store
            .clone()
            .filter(|_| super::web_host_bridge::bridge_enabled(&capabilities));
        let mounted = self
            .credential_origin(None)
            .filter(|_| !capabilities.is_empty());
        // The Nodes relay follows the bridge grant, not the panel id: its broker is the
        // registered origin the panel is mounted at, and its one target is the registration's
        // route. A bundled panel at the bridge's own origin has no mounted origin and no relay.
        let nodes = mounted
            .clone()
            .zip(self.orbit_route)
            .map(|(origin, route)| super::web_bridge::NodesTarget { origin, route });
        let allowed_origins = mounted.into_iter().collect();
        WebBridgeConfig {
            nodes,
            static_roots,
            capabilities,
            allowed_origins,
            requests_store,
            requests_origin: self.credential_origin(None),
            #[cfg(feature = "panel-api")]
            api_response_tx: None,
            host_runtime: None,
            #[cfg(feature = "panel-api")]
            hub: std::sync::Arc::default(),
        }
    }

    /// True when the local [`WebBridge`] URL + bearer token may be exposed to `base_url`.
    #[must_use]
    pub fn should_attach_bridge_credentials(&self, base_url: &str) -> bool {
        !self.effective_capabilities(base_url).is_empty()
    }

    fn resolved_base_url(&self, bridge_url: Option<&str>) -> String {
        if let Some(external) = &self.external_url {
            return external.clone();
        }
        let (Some(bridge_url), Some(static_root)) = (bridge_url, self.static_root.as_ref()) else {
            return String::new();
        };
        format!(
            "{bridge_url}/panels/{}/{}",
            self.id, static_root.entry_rel_path
        )
    }

    /// Resolves the final navigation URL and whether bridge credentials are authorized for it.
    ///
    /// Loopback URLs receive `?bridge=...&token=...` in the initial URL as well as
    /// `window.__connPanel.setBridge(...)`. Remote HTTPS URLs keep a clean navigation URL
    /// (so bearer tokens never hit HTTP logs or Service Worker cache keys) and receive credentials
    /// strictly in-memory via `window.__connPanel.setBridge(...)` on `PageLoaded`.
    #[must_use]
    pub fn resolve_target_url(&self, bridge: Option<(&str, &str)>) -> (String, bool) {
        let base_url = self.resolved_base_url(bridge.map(|(url, _)| url));
        let attach_credentials =
            bridge.is_some() && self.should_attach_bridge_credentials(&base_url);
        let target_url = if attach_credentials && super::addons::is_loopback_url(&base_url) {
            build_panel_url_with_bridge(&base_url, bridge)
        } else {
            base_url
        };
        (target_url, attach_credentials)
    }
}

/// The saved-requests file of a panel whose registration grants the bridge switch at its
/// registered origin, keyed by the panel's canonical registration id; `None` without the grant.
///
/// One switch grants the whole bridge, so any bridged registered panel (packaged, profile or
/// hosted) may keep saved requests. Each id has its own file, so a local add-on that shares a
/// display name with another panel never reads that panel's requests; `api-addon` keeps the
/// API Client's existing file.
fn trusted_requests_store(addon: &PanelAddon) -> Option<std::path::PathBuf> {
    #[cfg(feature = "panel-api")]
    if addon.placeholder.is_none()
        && addon
            .bridge_capabilities()
            .iter()
            .any(|cap| cap == CAPABILITY_API_SEND)
    {
        return conn_api_client::store::default_store_path()
            .and_then(|api| requests_store_for_id(&api, &addon.manifest.id));
    }
    #[cfg(not(feature = "panel-api"))]
    let _ = addon;
    None
}

/// `api-addon`'s saved requests stay in `api_store`; every other registration id gets
/// `panel-requests/<id>.json` beside it. An id that is not a valid registration id gets none.
#[cfg(feature = "panel-api")]
fn requests_store_for_id(api_store: &std::path::Path, id: &str) -> Option<std::path::PathBuf> {
    // A registration id (`[a-z0-9-]`, at most 64 bytes) is a safe file name: no dot, no slash.
    let file_safe = (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if !file_safe {
        return None;
    }
    if id == super::addons::API_CLIENT_ADDON_ID {
        return Some(api_store.to_path_buf());
    }
    Some(
        api_store
            .parent()?
            .join("panel-requests")
            .join(format!("{id}.json")),
    )
}

/// Active thread/project context pushed to `window.__connPanel.setContext(...)`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebPanelContext {
    #[cfg(feature = "panel-api")]
    #[serde(skip)]
    pub requests_scope: Option<conn_api_client::store::ApiProjectScope>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settings: Option<Map<String, Value>>,
    /// An opaque key for the owner's panels. Never parse it: it is not an environment id.
    pub owner_key: String,
    /// The Station environment that owns the panel: the one a host action such as
    /// `openPullRequestCode` must name as its `environmentId`. `None` when no environment is
    /// known yet; a page must then not send environment-bound actions.
    pub environment_id: Option<String>,
    pub thread_id: Option<String>,
    pub project_id: Option<String>,
    pub workspace_root: Option<String>,
    /// The owner's MCP scope. Every bridged host takes it from its owner, whatever its panel id.
    pub mcp: WebPanelMcpScope,
}

/// The MCP scope of a panel's owner (environment, thread, project), the same for every panel
/// the owner shows. A bridged host binds its MCP editor and sessions to it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebPanelMcpScope {
    /// The environment-qualified project key (`environment:project`), or `None` for a thread
    /// without a project (General).
    pub project_key: Option<String>,
    /// The local project folder MCP programs may start in: only for a project thread in the
    /// primary environment, never for General, a scratch project or a linked environment.
    pub workspace_root: Option<String>,
}

fn rgba_to_css(color: Rgba) -> String {
    let r = (color.r.clamp(0.0, 1.0) * 255.0).round() as u8;
    let g = (color.g.clamp(0.0, 1.0) * 255.0).round() as u8;
    let b = (color.b.clamp(0.0, 1.0) * 255.0).round() as u8;
    let a = color.a.clamp(0.0, 1.0);
    if (a * 255.0).round() as u8 == 255 {
        format!("#{r:02x}{g:02x}{b:02x}")
    } else {
        format!("rgba({r}, {g}, {b}, {a:.3})")
    }
}

/// Serializes Conn's [`Tokens`] into the `window.__connPanel.setTheme({ appearance, vars })` payload.
#[must_use]
pub fn theme_payload(tokens: &Tokens) -> Value {
    let appearance = match tokens.appearance {
        Appearance::Dark => "dark",
        Appearance::Light => "light",
    };

    let mut vars = Map::new();
    let entries: [(&str, String); 30] = [
        // The right-panel surface sits on Conn's shell card fill.
        ("--background", rgba_to_css(tokens.shell_card)),
        ("--foreground", rgba_to_css(tokens.foreground)),
        ("--muted", rgba_to_css(tokens.muted)),
        ("--muted-foreground", rgba_to_css(tokens.muted_foreground)),
        ("--card", rgba_to_css(tokens.card)),
        ("--card-foreground", rgba_to_css(tokens.card_foreground)),
        ("--popover", rgba_to_css(tokens.popover)),
        (
            "--popover-foreground",
            rgba_to_css(tokens.popover_foreground),
        ),
        ("--secondary", rgba_to_css(tokens.secondary)),
        (
            "--secondary-foreground",
            rgba_to_css(tokens.secondary_foreground),
        ),
        ("--border", rgba_to_css(tokens.border)),
        ("--ring", rgba_to_css(tokens.ring)),
        ("--primary", rgba_to_css(tokens.primary)),
        (
            "--primary-foreground",
            rgba_to_css(tokens.primary_foreground),
        ),
        ("--accent", rgba_to_css(tokens.accent)),
        ("--accent-foreground", rgba_to_css(tokens.accent_foreground)),
        ("--destructive", rgba_to_css(tokens.destructive)),
        (
            "--destructive-foreground",
            rgba_to_css(tokens.destructive_foreground),
        ),
        ("--success", rgba_to_css(tokens.success)),
        (
            "--success-foreground",
            rgba_to_css(tokens.success_foreground),
        ),
        ("--warning", rgba_to_css(tokens.warning)),
        (
            "--warning-foreground",
            rgba_to_css(tokens.warning_foreground),
        ),
        ("--info", rgba_to_css(tokens.info)),
        ("--info-foreground", rgba_to_css(tokens.info_foreground)),
        ("--code-background", rgba_to_css(tokens.code_background)),
        ("--shell-field", rgba_to_css(tokens.shell_field)),
        ("--shell-control", rgba_to_css(tokens.shell_control)),
        ("--shell-divider", rgba_to_css(tokens.shell_divider)),
        ("--radius", "0.5rem".to_owned()),
        ("--control-radius", "0.5rem".to_owned()),
    ];
    for (key, value) in entries {
        vars.insert(key.to_owned(), Value::String(value));
    }

    json!({
        "appearance": appearance,
        "vars": vars,
    })
}

/// Appends `?bridge=<url>&token=<token>` onto `base_url` when bridge credentials are provided.
#[must_use]
fn build_panel_url_with_bridge(base_url: &str, bridge: Option<(&str, &str)>) -> String {
    if base_url.is_empty() {
        return String::new();
    }
    let Some((bridge_url, token)) = bridge else {
        return base_url.to_owned();
    };
    let Ok(mut parsed) = url::Url::parse(base_url) else {
        return base_url.to_owned();
    };
    {
        let mut pairs = parsed.query_pairs_mut();
        pairs.append_pair("bridge", bridge_url);
        pairs.append_pair("token", token);
    }
    parsed.into()
}

fn escape_js_json(raw: String) -> String {
    raw.replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

/// Builds a race-safe JS call to `window.__connPanel.<method>(payload)`, queueing onto
/// `window.__connPanelPending` if the page's module script has not registered the global yet.
fn build_panel_call_js(kind: &str, method: &str, payload: &Value) -> Option<String> {
    let escaped = escape_js_json(serde_json::to_string(payload).ok()?);
    Some(format!(
        "(function(p){{\
            if(window.__connPanel&&typeof window.__connPanel.{method}===\"function\"){{\
                window.__connPanel.{method}(p);\
            }}else{{\
                (window.__connPanelPending=window.__connPanelPending||[]).push({{type:\"{kind}\",payload:p}});\
            }}\
        }})({escaped});"
    ))
}

/// Builds the `setBridge` call for a loaded document, or `None` when it must get nothing.
///
/// With an `authorized_origin` (remote panels), the loaded URL must have exactly that origin,
/// and the script re-checks `location.origin` so a navigation after the load event cannot
/// receive the token either.
fn build_bridge_delivery_js(
    authorized_origin: Option<&str>,
    loaded_url: &str,
    payload: &Value,
) -> Option<String> {
    let call = build_panel_call_js("bridge", "setBridge", payload)?;
    let Some(origin) = authorized_origin else {
        return Some(call);
    };
    if super::addons::origin_of_url(loaded_url).as_deref() != Some(origin) {
        return None;
    }
    let origin_json = serde_json::to_string(origin).ok()?;
    Some(format!("if(location.origin==={origin_json}){{{call}}}"))
}

/// The most one-way notices a cold page keeps until it loads.
const MAX_PENDING_NOTICES: usize = 4;

/// Builds a one-way `reportToolError({tool, message})` for a page served by this Mac's bridge,
/// or `None` unless the loaded document is at `local_origin`. The script re-checks
/// `location.origin`, so a navigation after the load event receives nothing.
fn build_local_tool_error_js(
    credential_origin: Option<&str>,
    local_origin: Option<&str>,
    loaded_url: &str,
    tool: &str,
    message: &str,
) -> Option<String> {
    let origin = local_origin?;
    if credential_origin != Some(origin)
        || super::addons::origin_of_url(loaded_url).as_deref() != Some(origin)
    {
        return None;
    }
    let call = build_panel_call_js(
        "toolError",
        "reportToolError",
        &json!({ "tool": tool, "message": message }),
    )?;
    let origin_json = serde_json::to_string(origin).ok()?;
    Some(format!("if(location.origin==={origin_json}){{{call}}}"))
}

/// Builds the document-start WebMCP (`navigator.modelContext`) adapter script injected into a
/// web panel's main frame before page scripts run.
///
/// Security invariants:
/// - Pinned to `expected_origin` when present (cross-origin documents never install the bridge).
/// - Keeps registered tool handlers inside a closure-private `Map`, reachable from CDP
///   `Runtime.evaluate` only via the per-host random `invoke_key`.
/// - Reports tool catalog updates and `requestUserInteraction` focus hints exclusively through
///   the per-host random `console_prefix`, capped at [`MAX_WEBMCP_TOOLS`] tools and
///   [`MAX_WEBMCP_CATALOG_BYTES`] bytes.
fn build_webmcp_bootstrap_js(
    expected_origin: &str,
    console_prefix: &str,
    invoke_key: &str,
) -> String {
    let origin_json = serde_json::to_string(expected_origin).unwrap_or_else(|_| "\"\"".to_owned());
    let prefix_json = serde_json::to_string(console_prefix).unwrap_or_else(|_| "\"\"".to_owned());
    let invoke_key_json = serde_json::to_string(invoke_key).unwrap_or_else(|_| "\"\"".to_owned());
    format!(
        "(function(expectedOrigin, prefix, invokeKey, maxTools, maxBytes, maxNameLen) {{\
            if (!expectedOrigin || window !== window.top || location.origin !== expectedOrigin) return;\
            if (typeof window[invokeKey] === \"function\") return;\
            const debug = console.debug.bind(console);\
            const stringify = JSON.stringify;\
            const parseJson = JSON.parse;\
            const defineProp = Object.defineProperty;\
            const hasOwn = Object.hasOwn;\
            const createObj = Object.create;\
            const isArray = Array.isArray;\
            const MapCtor = Map;\
            const mapGet = Map.prototype.get;\
            const mapSet = Map.prototype.set;\
            const mapHas = Map.prototype.has;\
            const mapDelete = Map.prototype.delete;\
            const mapClear = Map.prototype.clear;\
            const mapValues = Map.prototype.values;\
            const mapSizeDesc = Object.getOwnPropertyDescriptor(Map.prototype, \"size\");\
            const mapSize = mapSizeDesc && mapSizeDesc.get;\
            const scheduleMicrotask = typeof queueMicrotask === \"function\"\
                ? queueMicrotask.bind(globalThis)\
                : (fn) => Promise.resolve().then(fn);\
            const allowedAnnotationKeys = [\"readOnlyHint\", \"destructiveHint\", \"idempotentHint\", \"openWorldHint\", \"title\"];\
            const nullDesc = (value, configurable, enumerable, writable) => {{\
                const d = createObj(null);\
                d.value = value;\
                d.configurable = configurable;\
                d.enumerable = enumerable;\
                d.writable = writable;\
                return d;\
            }};\
            const utf8ByteLength = (str) => {{\
                let bytes = 0;\
                for (let i = 0; i < str.length; i++) {{\
                    const code = str.charCodeAt(i);\
                    if (code < 0x80) bytes += 1;\
                    else if (code < 0x800) bytes += 2;\
                    else if (code >= 0xd800 && code <= 0xdbff && i + 1 < str.length) {{\
                        const next = str.charCodeAt(i + 1);\
                        if (next >= 0xdc00 && next <= 0xdfff) {{ bytes += 4; i++; }}\
                        else bytes += 3;\
                    }} else bytes += 3;\
                }}\
                return bytes;\
            }};\
            const registry = new MapCtor();\
            const abortCleanups = new MapCtor();\
            const detachAbort = (name) => {{\
                const cleanup = mapGet.call(abortCleanups, name);\
                if (typeof cleanup === \"function\") {{\
                    mapDelete.call(abortCleanups, name);\
                    try {{ cleanup(); }} catch (_) {{}}\
                }}\
            }};\
            const detachAllAborts = () => {{\
                for (const cleanup of mapValues.call(abortCleanups)) {{\
                    if (typeof cleanup === \"function\") {{ try {{ cleanup(); }} catch (_) {{}} }}\
                }}\
                mapClear.call(abortCleanups);\
            }};\
            const emit = (payload) => {{\
                try {{\
                    const encoded = stringify(payload);\
                    if (typeof encoded === \"string\" && utf8ByteLength(encoded) <= maxBytes) {{\
                        debug(prefix + encoded);\
                    }}\
                }} catch (_) {{}}\
            }};\
            const snapshotFrom = (sourceMap) => {{\
                const list = [];\
                for (const entry of mapValues.call(sourceMap)) {{\
                    const out = {{\
                        name: entry.name,\
                        description: entry.description,\
                        inputSchema: entry.inputSchema,\
                    }};\
                    if (entry.annotations !== undefined) out.annotations = entry.annotations;\
                    list.push(out);\
                }}\
                return list;\
            }};\
            const measureCatalogBytes = (sourceMap) => {{\
                const encoded = stringify({{ type: \"webmcp:tools_changed\", tools: snapshotFrom(sourceMap) }});\
                if (typeof encoded !== \"string\") throw new TypeError(\"WebMCP tool catalog is not JSON-serializable\");\
                return utf8ByteLength(encoded);\
            }};\
            let notifyScheduled = false;\
            const scheduleNotifyTools = () => {{\
                if (notifyScheduled) return;\
                notifyScheduled = true;\
                scheduleMicrotask(() => {{\
                    notifyScheduled = false;\
                    emit({{ type: \"webmcp:tools_changed\", tools: snapshotFrom(registry) }});\
                }});\
            }};\
            const normalizeTool = (tool) => {{\
                if (!tool || typeof tool !== \"object\" || isArray(tool)) throw new TypeError(\"WebMCP tool must be an object\");\
                const rawName = hasOwn(tool, \"name\") ? tool.name : \"\";\
                const name = typeof rawName === \"string\" ? rawName.trim() : \"\";\
                if (!name || name.length > maxNameLen) throw new TypeError(\"WebMCP tool name must be a non-empty string up to \" + maxNameLen + \" chars\");\
                const execute = hasOwn(tool, \"execute\") ? tool.execute : undefined;\
                if (typeof execute !== \"function\") throw new TypeError(\"WebMCP tool execute must be a function\");\
                const rawDescription = hasOwn(tool, \"description\") ? tool.description : \"\";\
                const description = typeof rawDescription === \"string\" ? rawDescription : \"\";\
                const rawSchema = hasOwn(tool, \"inputSchema\") ? tool.inputSchema : undefined;\
                let inputSchema = {{ type: \"object\", properties: {{}} }};\
                if (rawSchema && typeof rawSchema === \"object\" && !isArray(rawSchema)) {{\
                    const clonedSchema = parseJson(stringify(rawSchema));\
                    if (!clonedSchema || typeof clonedSchema !== \"object\" || isArray(clonedSchema)) {{\
                        throw new TypeError(\"WebMCP tool inputSchema must be a JSON object\");\
                    }}\
                    inputSchema = clonedSchema;\
                }}\
                let annotations = undefined;\
                const rawAnnotations = hasOwn(tool, \"annotations\") ? tool.annotations : undefined;\
                if (rawAnnotations && typeof rawAnnotations === \"object\" && !isArray(rawAnnotations)) {{\
                    const filtered = {{}};\
                    let kept = 0;\
                    for (const key of allowedAnnotationKeys) {{\
                        if (hasOwn(rawAnnotations, key) && rawAnnotations[key] !== undefined) {{\
                            filtered[key] = rawAnnotations[key];\
                            kept++;\
                        }}\
                    }}\
                    if (kept > 0) annotations = parseJson(stringify(filtered));\
                }}\
                return {{ name, description, inputSchema, annotations, execute }};\
            }};\
            const nativeMc = navigator.modelContext;\
            const adapter = {{\
                registerTool(tool, options) {{\
                    const entry = normalizeTool(tool);\
                    const signal = options && typeof options === \"object\" && hasOwn(options, \"signal\") ? options.signal : undefined;\
                    if (signal && signal.aborted) return;\
                    const existed = mapHas.call(registry, entry.name);\
                    if (!existed && mapSize.call(registry) >= maxTools) {{\
                        throw new RangeError(\"WebMCP tool limit exceeded\");\
                    }}\
                    const previous = existed ? mapGet.call(registry, entry.name) : undefined;\
                    mapSet.call(registry, entry.name, entry);\
                    let catalogBytes = 0;\
                    try {{\
                        catalogBytes = measureCatalogBytes(registry);\
                    }} catch (err) {{\
                        if (existed) mapSet.call(registry, entry.name, previous);\
                        else mapDelete.call(registry, entry.name);\
                        throw err;\
                    }}\
                    if (catalogBytes > maxBytes) {{\
                        if (existed) mapSet.call(registry, entry.name, previous);\
                        else mapDelete.call(registry, entry.name);\
                        throw new RangeError(\"WebMCP tool catalog size limit exceeded\");\
                    }}\
                    detachAbort(entry.name);\
                    if (signal && typeof signal.addEventListener === \"function\") {{\
                        const onAbort = () => {{\
                            if (mapGet.call(registry, entry.name) === entry) {{\
                                mapDelete.call(registry, entry.name);\
                                mapDelete.call(abortCleanups, entry.name);\
                                scheduleNotifyTools();\
                            }}\
                        }};\
                        signal.addEventListener(\"abort\", onAbort, {{ once: true }});\
                        mapSet.call(abortCleanups, entry.name, () => {{\
                            if (typeof signal.removeEventListener === \"function\") {{\
                                signal.removeEventListener(\"abort\", onAbort);\
                            }}\
                        }});\
                    }}\
                    if (nativeMc && typeof nativeMc.registerTool === \"function\") {{\
                        try {{ nativeMc.registerTool(tool, options); }} catch (_) {{}}\
                    }}\
                    scheduleNotifyTools();\
                }},\
                unregisterTool(name) {{\
                    const trimmed = typeof name === \"string\" ? name.trim() : \"\";\
                    const removed = trimmed ? mapDelete.call(registry, trimmed) : false;\
                    if (removed) detachAbort(trimmed);\
                    if (nativeMc && typeof nativeMc.unregisterTool === \"function\") {{\
                        try {{ nativeMc.unregisterTool(name); }} catch (_) {{}}\
                    }}\
                    if (removed) scheduleNotifyTools();\
                }},\
                provideContext(options) {{\
                    const list = options && typeof options === \"object\" && hasOwn(options, \"tools\") && isArray(options.tools)\
                        ? options.tools\
                        : [];\
                    const nextRegistry = new MapCtor();\
                    for (const item of list) {{\
                        const entry = normalizeTool(item);\
                        if (!mapHas.call(nextRegistry, entry.name) && mapSize.call(nextRegistry) >= maxTools) {{\
                            throw new RangeError(\"WebMCP tool limit exceeded\");\
                        }}\
                        mapSet.call(nextRegistry, entry.name, entry);\
                    }}\
                    if (measureCatalogBytes(nextRegistry) > maxBytes) {{\
                        throw new RangeError(\"WebMCP tool catalog size limit exceeded\");\
                    }}\
                    detachAllAborts();\
                    mapClear.call(registry);\
                    for (const entry of mapValues.call(nextRegistry)) {{\
                        mapSet.call(registry, entry.name, entry);\
                    }}\
                    if (nativeMc && typeof nativeMc.provideContext === \"function\") {{\
                        try {{ nativeMc.provideContext(options); }} catch (_) {{}}\
                    }}\
                    scheduleNotifyTools();\
                }},\
                clearContext() {{\
                    detachAllAborts();\
                    mapClear.call(registry);\
                    if (nativeMc && typeof nativeMc.clearContext === \"function\") {{\
                        try {{ nativeMc.clearContext(); }} catch (_) {{}}\
                    }}\
                    scheduleNotifyTools();\
                }},\
            }};\
            try {{\
                defineProp(navigator, \"modelContext\", nullDesc(adapter, true, true, false));\
            }} catch (_) {{}}\
            defineProp(window, invokeKey, nullDesc(async function(toolName, args) {{\
                if (location.origin !== expectedOrigin) return {{ handled: false, hasTools: false }};\
                const entry = mapGet.call(registry, toolName);\
                if (!entry) return {{ handled: false, hasTools: mapSize.call(registry) > 0 }};\
                let active = true;\
                const client = {{\
                    async requestUserInteraction(callback) {{\
                        if (!active) throw new Error(\"WebMCP tool invocation has already finished\");\
                        emit({{ type: \"webmcp:focus_requested\" }});\
                        if (typeof callback === \"function\") return await callback();\
                        return undefined;\
                    }},\
                }};\
                try {{\
                    const value = await entry.execute(args, client);\
                    return {{ handled: true, value }};\
                }} finally {{\
                    active = false;\
                }}\
            }}, false, false, false));\
            emit({{ type: \"webmcp:reset\" }});\
        }})({origin_json}, {prefix_json}, {invoke_key_json}, {MAX_WEBMCP_TOOLS}, {MAX_WEBMCP_CATALOG_BYTES}, {MAX_WEBMCP_TOOL_NAME_LEN});"
    )
}

/// Validates and parses a `webmcp:tools_changed` console message payload from a panel surface.
fn parse_webmcp_tools_message(value: &Value) -> Option<Vec<PanelAddonTool>> {
    let serialized_len = serde_json::to_vec(value).ok()?.len();
    if serialized_len > MAX_WEBMCP_CATALOG_BYTES {
        return None;
    }
    let raw_tools = value.get("tools")?.as_array()?;
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(raw_tools.len().min(MAX_WEBMCP_TOOLS));
    for item in raw_tools.iter().take(MAX_WEBMCP_TOOLS) {
        let Some(name) = item
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.chars().count() <= MAX_WEBMCP_TOOL_NAME_LEN)
        else {
            continue;
        };
        if !seen.insert(name.to_owned()) {
            continue;
        }
        let description = item
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_owned();
        let input_schema = item
            .get("inputSchema")
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
        let annotations = item
            .get("annotations")
            .and_then(Value::as_object)
            .and_then(|map| {
                let mut filtered = serde_json::Map::new();
                for &key in ALLOWED_WEBMCP_ANNOTATION_KEYS {
                    if let Some(val) = map.get(key)
                        && !val.is_null()
                    {
                        filtered.insert(key.to_owned(), val.clone());
                    }
                }
                (!filtered.is_empty()).then_some(Value::Object(filtered))
            });
        out.push(PanelAddonTool {
            name: name.to_owned(),
            description,
            input_schema,
            annotations,
        });
    }
    Some(out)
}

/// Builds an async JS expression invoking a panel tool via WebMCP (`navigator.modelContext`) first,
/// falling back seamlessly to `window.__connPanel.handleToolCall(tool, args)`. Briefly waits on
/// cold boot for either registration path to appear.
fn build_tool_call_js(
    tool: &str,
    args: &Value,
    webmcp_invoke_key: Option<&str>,
    expected_origin: Option<&str>,
) -> Result<String, String> {
    let tool_json = escape_js_json(
        serde_json::to_string(tool)
            .map_err(|err| format!("failed to serialize tool name: {err}"))?,
    );
    let args_json = escape_js_json(
        serde_json::to_string(args)
            .map_err(|err| format!("failed to serialize tool args: {err}"))?,
    );
    let invoke_key_json = match webmcp_invoke_key {
        Some(key) => escape_js_json(
            serde_json::to_string(key)
                .map_err(|err| format!("failed to serialize invoke key: {err}"))?,
        ),
        None => "null".to_owned(),
    };
    let origin_json = match expected_origin {
        Some(origin) => escape_js_json(
            serde_json::to_string(origin)
                .map_err(|err| format!("failed to serialize expected origin: {err}"))?,
        ),
        None => "null".to_owned(),
    };
    Ok(format!(
        "(async function(tool, args, invokeKey, expectedOrigin) {{\
            if (expectedOrigin && location.origin !== expectedOrigin) {{\
                throw new Error(\"Panel origin mismatch\");\
            }}\
            const deadline = Date.now() + 5000;\
            while (true) {{\
                let webmcp = null;\
                if (invokeKey && typeof window[invokeKey] === \"function\") {{\
                    webmcp = await window[invokeKey](tool, args);\
                    if (webmcp && webmcp.handled) return webmcp.value;\
                }}\
                if (window.__connPanel && typeof window.__connPanel.handleToolCall === \"function\") {{\
                    return await window.__connPanel.handleToolCall(tool, args);\
                }}\
                if (webmcp && webmcp.hasTools) {{\
                    throw new Error(\"Unknown WebMCP tool: \" + tool);\
                }}\
                if (Date.now() >= deadline) {{\
                    throw new Error(\"Panel does not implement navigator.modelContext or window.__connPanel.handleToolCall\");\
                }}\
                await new Promise((resolve) => setTimeout(resolve, 50));\
            }}\
        }})({tool_json}, {args_json}, {invoke_key_json}, {origin_json})"
    ))
}

/// Extracts a return value or error message from a CDP `Runtime.evaluate` reply payload.
fn parse_cdp_eval_reply(reply: &Value) -> Result<Value, String> {
    if let Some(details) = reply.get("exceptionDetails") {
        let message = details
            .pointer("/exception/description")
            .and_then(Value::as_str)
            .or_else(|| details.pointer("/exception/value").and_then(Value::as_str))
            .or_else(|| details.get("text").and_then(Value::as_str))
            .unwrap_or("Uncaught exception in panel tool handler");
        return Err(message.to_owned());
    }
    Ok(reply
        .pointer("/result/value")
        .cloned()
        .unwrap_or(Value::Null))
}

fn evaluate_tool_call_on_cdp(
    cdp: Arc<dyn Cdp>,
    tool: &str,
    args: &Value,
    webmcp_invoke_key: Option<&str>,
    expected_origin: Option<&str>,
    timeout: Duration,
) -> oneshot::Receiver<Result<Value, String>> {
    let (result_tx, result_rx) = oneshot::channel();
    let expression = match build_tool_call_js(tool, args, webmcp_invoke_key, expected_origin) {
        Ok(expr) => expr,
        Err(err) => {
            let _ = result_tx.send(Err(err));
            return result_rx;
        }
    };
    let tool_name = tool.to_owned();
    conn_ui::RT.spawn(async move {
        let reply = cdp.send(
            "Runtime.evaluate",
            json!({
                "expression": expression, "awaitPromise": true, "returnByValue": true,
            }),
        );
        let outcome = match tokio::time::timeout(timeout, reply).await {
            Ok(Ok(reply)) => parse_cdp_eval_reply(&reply),
            Ok(Err(err)) => Err(format!(
                "CDP evaluation failed for tool '{tool_name}': {err}"
            )),
            Err(_) => Err(format!(
                "Tool call '{tool_name}' timed out after {}s",
                timeout.as_secs()
            )),
        };
        let _ = result_tx.send(outcome);
    });
    result_rx
}

/// The size a hidden panel's page gets until the panel is laid out.
/// The browser profile of a panel page held to `policy`: a static page its own bridge serves
/// (`mounted_origin == bridge_origin`) gets a memory-only profile of its own, so static panels
/// open side by side in several threads, or parked, never share cookies or storage; every other
/// panel (a stable origin, or one not mounted yet) keeps its persistent profile by panel id.
fn panel_profile(policy: &PanelNetworkPolicy, panel_id: &str) -> conn_web::BrowserProfile {
    static NEXT_EPHEMERAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    if policy.is_bridge_served() {
        conn_web::BrowserProfile::Ephemeral(
            NEXT_EPHEMERAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        )
    } else {
        conn_web::BrowserProfile::panel(panel_id)
    }
}

const HIDDEN_PAGE_BOUNDS: conn_web::Rect = conn_web::Rect {
    x: 0.0,
    y: 0.0,
    width: 900.0,
    height: 700.0,
};

/// The query parameters that carry a loopback panel's bridge credentials in its address.
pub const BRIDGE_URL_PARAMS: [&str; 2] = ["bridge", "token"];

/// [`BRIDGE_URL_PARAMS`] as the preview policy's private parameters, which the preview host
/// cuts from every answer a panel tab gives.
pub fn bridge_url_params() -> Vec<String> {
    BRIDGE_URL_PARAMS
        .iter()
        .map(|&key| key.to_owned())
        .collect()
}

/// `raw` without the bridge credentials a loopback panel's address carries, so they never reach
/// the server or an agent through the tab's reported address. The same cut as every answer's.
fn public_panel_url(raw: &str) -> String {
    conn_preview_driver::strip_query_params(raw, &bridge_url_params())
}

/// What a web panel tells its owner.
#[derive(Debug)]
pub enum WebPanelEvent {
    CallsFinished,
    /// The panel loaded a page; the preview host reports its address.
    PageChanged,
    /// A WebMCP tool called `client.requestUserInteraction(...)` asking Conn to surface the tab.
    FocusRequested,
    /// The user clicked "Open in Database" on the docked debug toolbar of a bridged panel: the
    /// Database panel shows the SQL without running it.
    #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
    OpenQuery(String),
    /// The docked debug toolbar asked to open a source file (relative to the project root) in
    /// the Files panel.
    #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
    OpenSource {
        file: String,
        line: Option<usize>,
    },
    /// The user clicked a link off the panel's origin, or a new-tab link: it opens in a browser
    /// tab, and the panel stays where it is.
    OpenTab {
        url: String,
        background: bool,
    },
    /// A bridged web panel dispatched a validated host shell intent (`POST /conn/host-action`).
    HostAction(super::web_host_bridge::HostPanelAction),
}

struct PendingToolCall {
    id: u64,
    tool: String,
    args: Value,
    timeout: Duration,
    /// The context the call was made in, when it must not run in another one.
    context: Option<WebPanelContext>,
    reply: oneshot::Sender<Result<Value, String>>,
}

/// A queued call bound to a context runs only while the panel still shows that context.
fn queued_call_context_holds(
    expected: Option<&WebPanelContext>,
    current: &WebPanelContext,
) -> Result<(), String> {
    match expected {
        Some(expected) if expected != current => Err(
            "The thread or project changed before the panel loaded, so Conn did not run this."
                .to_owned(),
        ),
        _ => Ok(()),
    }
}

/// A one-way notice for a page that has not loaded yet, bound to the context it was raised in.
struct PendingNotice {
    tool: String,
    message: String,
    context: WebPanelContext,
}

/// Supplies a separate scripted CDP page for each host in headless routing tests.
#[cfg(any(test, feature = "test-support"))]
pub struct TestPanelPages {
    pub make_page: fn(&WebPanelContext) -> Arc<dyn Cdp>,
    pub loaded: bool,
}
#[cfg(any(test, feature = "test-support"))]
impl fmt::Debug for TestPanelPages {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TestPanelPages")
            .field("loaded", &self.loaded)
            .finish_non_exhaustive()
    }
}
#[cfg(any(test, feature = "test-support"))]
impl gpui_kit::Global for TestPanelPages {}

/// GPUI entity hosting a mini web-app panel inside an offscreen CEF surface with live theme,
/// context, authenticated loopback bridge, static asset serving, and Annotator surface sync.
pub struct WebPanelHost {
    surface: Entity<IsolatedSurface>,
    #[cfg(any(test, feature = "test-support"))]
    test_page: Option<Arc<dyn Cdp>>,
    #[cfg(any(test, feature = "test-support"))]
    invoked_tools_for_test: Vec<String>,
    #[cfg(any(test, feature = "test-support"))]
    reloads_for_test: usize,
    /// What reached the page, in order: `"bridge"`, `"theme"`, `"context"`.
    #[cfg(any(test, feature = "test-support"))]
    deliveries_for_test: std::cell::RefCell<Vec<&'static str>>,
    _surface_sub: Subscription,
    bridge: Option<WebBridge>,
    attach_bridge_credentials: bool,
    /// Set for remote panels: credentials go only to documents of this exact origin.
    bridge_origin: Option<String>,
    tokens: Tokens,
    context: WebPanelContext,
    page_loaded: bool,
    /// The panel's id, for its error state's stable accessibility ids.
    panel_id: String,
    /// The panel's name, for its error state's label.
    label: String,
    /// Why the page did not load, while it has not. The page then gets no bridge credentials,
    /// theme or context, and queued tool calls wait.
    load_failure: Option<conn_web::PageFailure>,
    /// The error state's Retry, a tab stop.
    retry_focus: gpui_kit::FocusHandle,
    calls: usize,
    pub last_used: std::time::Instant,
    /// Whether the panel has a tab open in its thread, so its page stays alive while hidden.
    /// A host without one was mounted only for an agent and may be released when idle.
    tab_open: bool,
    next_tool_call_id: u64,
    pending_tool_calls: Vec<PendingToolCall>,
    pending_notices: Vec<PendingNotice>,
    /// The address the panel was made with, credentials included.
    target_url: String,
    /// The main frame's address: the last load, or a same-document change such as the
    /// `pushState` of a single-page panel.
    address: Option<String>,
    /// The name agents see for this panel's desktop tabs, such as "Orbit (panel)".
    preview_title: String,
    /// The desktop tabs agents drive this panel through: one per thread that holds it.
    preview_handles: Vec<(BrowserTabId, Arc<BrowserHandle>)>,
    /// Whether the page's control went to the handles since the page was made.
    control_attached: bool,
    /// The desktop tab whose thread the shared page shows now. Agents of other threads holding
    /// this panel are refused while it shows someone else's.
    serving: tokio::sync::watch::Sender<Option<BrowserTabId>>,
    /// Per-host secret window property name used by CDP `Runtime.evaluate` to dispatch WebMCP
    /// tools stored in the bootstrap script's private closure registry.
    webmcp_invoke_key: String,
    /// Live WebMCP tools reported by this panel via `navigator.modelContext`, when any mutation
    /// has occurred in the active document.
    live_tools: Option<Vec<PanelAddonTool>>,
    /// Waiters awaiting initial WebMCP tool discovery for a cold-booted panel.
    next_tools_waiter_id: u64,
    pending_tools_waiters: Vec<(u64, oneshot::Sender<Option<Vec<PanelAddonTool>>>)>,
    /// Live `Connection` handle forwarded to this panel's bundled host bridge (for primary or
    /// linked environments).
    connection_tx: tokio::sync::watch::Sender<Option<conn_client::Connection>>,
    /// Task draining validated `HostPanelAction` intents from the bundled host bridge.
    _host_action_task: Option<gpui_kit::Task<()>>,
    /// The host's own sender on the host action channel. The bridge's sender drops on the bridge
    /// runtime's thread when the bridge shuts down, and a Tokio receiver is woken only when its
    /// last sender drops: while the host lives, that runtime drop wakes no waiting host action
    /// task (GPUI's test scheduler rejects a UI wake from another thread). When the host goes, the
    /// task above is cancelled first, so whichever sender drops last finds no waiting receiver to
    /// wake.
    _host_action_tx: Option<tokio::sync::mpsc::Sender<super::web_host_bridge::HostPanelAction>>,
    /// Docked native debug toolbar for a panel that holds the bridge switch.
    #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
    laravel_toolbar: Option<Entity<WebToolbar>>,
    #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
    toolbar_visible: bool,
    #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
    toolbar_area: Option<Rc<Cell<Option<conn_web::Rect>>>>,
    #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
    _toolbar_subs: Vec<Subscription>,
    #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
    _toolbar_task: Option<gpui_kit::Task<()>>,
    /// The host's own sender on the toolbar's API response channel. The bridge's sender drops on
    /// the bridge runtime's thread when the bridge shuts down, and a Tokio receiver is woken only
    /// when its last sender drops: while the host lives, that runtime drop wakes no waiting toolbar
    /// task (GPUI's test scheduler rejects a UI wake from another thread). When the host goes, the
    /// toolbar task above is cancelled first, so whichever sender drops last finds no waiting
    /// receiver to wake.
    #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
    _api_response_tx:
        Option<tokio::sync::mpsc::Sender<(String, String, conn_api_client::ApiResponse)>>,
}

impl EventEmitter<WebPanelEvent> for WebPanelHost {}

impl Drop for WebPanelHost {
    fn drop(&mut self) {
        self.detach_preview();
    }
}

impl fmt::Debug for WebPanelHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebPanelHost")
            .field("bridge", &self.bridge)
            .field("context", &self.context)
            .field("page_loaded", &self.page_loaded)
            .finish_non_exhaustive()
    }
}

/// Whether a tool call queued for a cold page requires the thread/project context to match on load.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolCallContextScope {
    Any,
    Bound,
}

impl WebPanelHost {
    /// Lazily starts the loopback [`WebBridge`] and mounts the offscreen CEF surface for `config`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn new(
        config: WebPanelConfig,
        tokens: Tokens,
        context: WebPanelContext,
        card_clip: conn_ui::chrome::CardClip,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        Self::new_with_host_runtime(config, tokens, context, None, None, card_clip, window, cx)
    }

    /// Lazily starts the loopback [`WebBridge`] with optional live `Connection` and app-level
    /// [`crate::orbit_tasks::OrbitTasksRuntime`] handles for trusted bundled panels.
    #[expect(
        clippy::too_many_arguments,
        reason = "mounts web panel with host config, theme, context, live connection, and Orbit runtime"
    )]
    pub fn new_with_host_runtime(
        config: WebPanelConfig,
        tokens: Tokens,
        context: WebPanelContext,
        connection: Option<conn_client::Connection>,
        orbit_tasks: Option<Arc<crate::orbit_tasks::OrbitTasksRuntime>>,
        card_clip: conn_ui::chrome::CardClip,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let (connection_tx, connection_rx) = tokio::sync::watch::channel(connection);
        let mut host_action_rx = None;
        let mut host_action_tx = None;
        #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
        let mut api_response_rx = None;
        #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
        let mut api_response_tx = None;
        let bridge = if config.needs_bridge() {
            // Only a panel that needs a bridge may start the persistent panel service.
            crate::panel_service::request();
            let mut bridge_config = config.bridge_config();
            // The toolbar's response feed follows the bridge grant, like saved requests.
            #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
            if super::web_host_bridge::bridge_enabled(&bridge_config.capabilities) {
                let (tx, rx) = tokio::sync::mpsc::channel(32);
                api_response_tx = Some(tx.clone());
                bridge_config.api_response_tx = Some(tx);
                api_response_rx = Some(rx);
            }
            // The bridge switch wires the whole host side: the owner's connection for Conn calls
            // and streams, the Orbit Tasks feed, and the host action channel.
            if super::web_host_bridge::bridge_enabled(&bridge_config.capabilities) {
                let (action_tx, action_rx) = tokio::sync::mpsc::channel(32);
                host_action_tx = Some(action_tx.clone());
                host_action_rx = Some(action_rx);
                bridge_config.host_runtime = Some(super::web_host_bridge::HostBridgeRuntime {
                    connection: Some(connection_rx),
                    orbit_tasks,
                    host_action_tx: Some(action_tx),
                });
            }
            match WebBridge::start_with_config(bridge_config) {
                Ok(bridge) => Some(bridge),
                Err(err) => {
                    log::warn!("could not start web panel loopback bridge: {err}");
                    None
                }
            }
        } else {
            None
        };
        let _host_action_task = if bridge.is_some() {
            host_action_rx.map(|mut rx| {
                cx.spawn(async move |this, cx| {
                    while let Some(action) = rx.recv().await {
                        if this
                            .update(cx, |_, cx| cx.emit(WebPanelEvent::HostAction(action)))
                            .is_err()
                        {
                            break;
                        }
                    }
                })
            })
        } else {
            None
        };
        #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
        let (laravel_toolbar, toolbar_visible, toolbar_area, _toolbar_subs, _toolbar_task) =
            if bridge.is_some()
                && let Some(mut rx) = api_response_rx
            {
                let area = Rc::new(Cell::new(None));
                let tab_key = api_toolbar_tab_key(&context);
                let root = context.workspace_root.clone().map(std::path::PathBuf::from);
                let toolbar_clip = card_clip.clone();
                let toolbar = cx.new(|cx| {
                    let mut bar = WebToolbar::new(
                        tokens.clone(),
                        Rc::new(RefCell::new(None)),
                        area.clone(),
                        cx,
                    )
                    .with_frame_corners(move |bounds| toolbar_clip.frame_corners(bounds));
                    bar.set_tab_key(&tab_key, cx);
                    bar.set_project_root(root, cx);
                    bar
                });
                let initial_visible = toolbar.read(cx).is_visible();
                let event_sub =
                    cx.subscribe(&toolbar, |_, _, event: &WebToolbarEvent, cx| match event {
                        WebToolbarEvent::OpenQuery(sql) => {
                            cx.emit(WebPanelEvent::OpenQuery(sql.clone()));
                        }
                        WebToolbarEvent::OpenSource { file, line } => {
                            cx.emit(WebPanelEvent::OpenSource {
                                file: file.clone(),
                                line: *line,
                            });
                        }
                    });
                let observe_sub = cx.observe(&toolbar, |host, toolbar, cx| {
                    let visible = toolbar.read(cx).is_visible();
                    if host.toolbar_visible != visible {
                        host.toolbar_visible = visible;
                        cx.notify();
                    }
                });
                let task = cx.spawn(async move |this, cx| {
                    while let Some((method, url, response)) = rx.recv().await {
                        let Ok(()) = this.update(cx, |host, cx| {
                            if let Some(toolbar) = &host.laravel_toolbar {
                                toolbar.update(cx, |bar, cx| {
                                    bar.receive_http_response(&method, &url, &response, cx);
                                });
                                let visible = toolbar.read(cx).is_visible();
                                if host.toolbar_visible != visible {
                                    host.toolbar_visible = visible;
                                    cx.notify();
                                }
                            }
                        }) else {
                            break;
                        };
                    }
                });
                (
                    Some(toolbar),
                    initial_visible,
                    Some(area),
                    vec![event_sub, observe_sub],
                    Some(task),
                )
            } else {
                (None, false, None, Vec::new(), None)
            };
        #[cfg(feature = "panel-api")]
        if let Some(bridge) = &bridge {
            bridge.set_requests_scope(context.requests_scope.as_ref());
        }
        let bridge_url_owned = bridge.as_ref().map(WebBridge::url);
        let bridge_parts = bridge
            .as_ref()
            .zip(bridge_url_owned.as_deref())
            .map(|(bridge, url)| (url, bridge.token()));
        let (target_url, attach_bridge_credentials) = config.resolve_target_url(bridge_parts);
        let config_bridge_origin = config.credential_origin(bridge_url_owned.as_deref());
        // The page reaches its exact mounted origin and its own bridge, and nothing else: Chromium
        // refuses every other request before it leaves.
        let panel_policy = PanelNetworkPolicy::for_panel(&config, bridge_url_owned.as_deref());
        let profile = panel_profile(&panel_policy, &config.id);
        let network_policy: Arc<dyn conn_web::RequestPolicy> = Arc::new(panel_policy);
        let ax_id = format!("web-panel-{}", config.id);
        let panel_id = config.id.clone();
        let annotator_id = format!("web-panel.{}.{}", config.id, cx.entity_id().as_u64());
        let label = config.label;
        let panel_label = label.clone();
        let preview_title = format!("{label} (panel)");
        let surface_url = target_url.clone();
        let surface_url_origin = target_url.clone();
        let webmcp_console_prefix = format!("__conn_webmcp_{}:", uuid::Uuid::new_v4().simple());
        let webmcp_invoke_key = format!("__connWebMcpInvoke_{}", uuid::Uuid::new_v4().simple());
        let expected_origin = super::addons::origin_of_url(&surface_url_origin);
        let bootstrap_origin = expected_origin.clone();
        let bootstrap_prefix = webmcp_console_prefix.clone();
        let bootstrap_invoke_key = webmcp_invoke_key.clone();
        let surface = cx.new(|cx| {
            // Every host of this panel id shares the panel's own profile, but a static page its
            // own bridge serves gets one of its own; no other page uses either.
            let mut surface = IsolatedSurface::new_url(
                surface_url,
                profile,
                ax_id,
                label.clone(),
                card_clip,
                tokens.clone(),
                window,
                cx,
            );
            // A page that does not load shows why, and is never treated as loaded.
            surface.report_load_failures();
            // An open panel out of sight (another tab, another thread, behind the task agent)
            // keeps its timers, streams and bridge running; it only stops painting.
            surface.keep_running_while_hidden();
            surface.set_annotator_surface(
                annotator_id,
                label,
                crate::annotator_surfaces::SurfaceState::web_panel(
                    config.id,
                    config.is_preview_route,
                    bridge.as_ref().map(WebBridge::token),
                ),
            );
            // The panel never leaves the origin it was made with, whatever it clicks or follows,
            // and its page loads nothing beyond that origin and its bridge.
            surface.set_navigation_origin(expected_origin);
            surface.set_request_policy(network_policy);
            surface.set_console_prefix(webmcp_console_prefix);
            // The WebMCP bootstrap runs before the page's own scripts in documents of exactly the
            // panel's origin, and nowhere else.
            if let Some(origin) = bootstrap_origin {
                let source =
                    build_webmcp_bootstrap_js(&origin, &bootstrap_prefix, &bootstrap_invoke_key);
                surface.set_document_start_script(origin, source);
            }
            surface
        });
        let surface_sub = cx.subscribe(&surface, |this, _, event: &SurfaceEvent, cx| {
            #[cfg(feature = "panel-api")]
            if let Some(nodes) = this.bridge.as_ref().and_then(|b| b.nodes.as_ref()) {
                match event {
                    SurfaceEvent::UserInput => nodes.user_input(),
                    SurfaceEvent::PageLoaded { .. } | SurfaceEvent::LoadFailed(_) => {
                        nodes.revoke("Panel navigated");
                    }
                    _ => {}
                }
            }
            match event {
                SurfaceEvent::PageLoaded { url } => {
                    this.page_loaded = true;
                    this.load_failure = None;
                    this.address = Some(url.clone());
                    let expected = super::addons::origin_of_url(&this.target_url);
                    if expected.is_some() && super::addons::origin_of_url(url) != expected {
                        this.live_tools = None;
                    }
                    this.push_bridge(url, cx);
                    this.push_theme(cx);
                    this.push_context(cx);
                    this.flush_pending_tool_calls(cx);
                    this.flush_pending_notices(cx);
                    this.sync_preview_handles(cx);
                    this.schedule_tools_waiter_flush(cx);
                    cx.emit(WebPanelEvent::PageChanged);
                }
                SurfaceEvent::LoadFailed(failure) => this.load_failed(failure.clone(), cx),
                SurfaceEvent::AddressChanged { url } => this.address_changed(url, cx),
                SurfaceEvent::OpenTab(request) => cx.emit(WebPanelEvent::OpenTab {
                    url: request.url.clone(),
                    background: request.background,
                }),
                SurfaceEvent::Message(value) => this.handle_surface_message(value, cx),
                SurfaceEvent::UserInput => {}
            }
        });

        #[cfg(any(test, feature = "test-support"))]
        let test_page = cx
            .try_global::<TestPanelPages>()
            .map(|pages| (pages.make_page)(&context));
        Self {
            #[cfg(any(test, feature = "test-support"))]
            page_loaded: cx
                .try_global::<TestPanelPages>()
                .is_some_and(|pages| pages.loaded),
            #[cfg(any(test, feature = "test-support"))]
            test_page,
            #[cfg(any(test, feature = "test-support"))]
            invoked_tools_for_test: Vec::new(),
            #[cfg(any(test, feature = "test-support"))]
            reloads_for_test: 0,
            #[cfg(any(test, feature = "test-support"))]
            deliveries_for_test: std::cell::RefCell::new(Vec::new()),
            surface,
            _surface_sub: surface_sub,
            bridge,
            attach_bridge_credentials,
            bridge_origin: config_bridge_origin,
            tokens,
            context,
            #[cfg(not(any(test, feature = "test-support")))]
            page_loaded: false,
            panel_id,
            label: panel_label,
            load_failure: None,
            retry_focus: cx.focus_handle().tab_index(0).tab_stop(true),
            next_tool_call_id: 1,
            calls: 0,
            last_used: std::time::Instant::now(),
            tab_open: false,
            pending_tool_calls: Vec::new(),
            pending_notices: Vec::new(),
            target_url,
            address: None,
            preview_title,
            preview_handles: Vec::new(),
            control_attached: false,
            serving: tokio::sync::watch::Sender::new(None),
            webmcp_invoke_key,
            live_tools: None,
            next_tools_waiter_id: 1,
            pending_tools_waiters: Vec::new(),
            connection_tx,
            _host_action_task,
            _host_action_tx: host_action_tx,
            #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
            laravel_toolbar,
            #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
            toolbar_visible,
            #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
            toolbar_area,
            #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
            _toolbar_subs,
            #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
            _toolbar_task,
            #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
            _api_response_tx: api_response_tx,
        }
    }

    /// Updates the live `Connection` routed by this panel's bundled host bridge, avoiding
    /// redundant notifications (and SSE stream churn) when the handle points to the same server
    /// connection.
    pub fn set_connection(&mut self, connection: Option<conn_client::Connection>) {
        self.connection_tx.send_if_modified(|current| {
            let unchanged = match (current.as_ref(), connection.as_ref()) {
                (Some(a), Some(b)) => a.same_connection(b),
                (None, None) => true,
                _ => false,
            };
            if unchanged {
                false
            } else {
                *current = connection;
                true
            }
        });
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn connection_for_test(&self) -> Option<conn_client::Connection> {
        self.connection_tx.borrow().clone()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn subscribe_connection_for_test(
        &self,
    ) -> tokio::sync::watch::Receiver<Option<conn_client::Connection>> {
        self.connection_tx.subscribe()
    }

    /// Returns the live WebMCP tools reported by this panel's active document, if any.
    #[must_use]
    pub fn live_tools(&self) -> Option<&[PanelAddonTool]> {
        self.live_tools.as_deref()
    }

    /// Waits for live WebMCP tools to be reported by a newly booted panel, or until `timeout`
    /// elapses after load.
    pub fn wait_for_tools(
        &mut self,
        timeout: Duration,
        cx: &mut Context<'_, Self>,
    ) -> oneshot::Receiver<Option<Vec<PanelAddonTool>>> {
        let (tx, rx) = oneshot::channel();
        if self.live_tools.is_some() {
            let _ = tx.send(self.live_tools.clone());
            return rx;
        }
        if self.page_loaded || self.page_unavailable_reason(cx).is_some() {
            let _ = tx.send(self.live_tools.clone());
            return rx;
        }
        let waiter_id = self.next_tools_waiter_id;
        self.next_tools_waiter_id = self.next_tools_waiter_id.wrapping_add(1);
        self.pending_tools_waiters.push((waiter_id, tx));
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(timeout).await;
            let _ = this.update(cx, |host, _| {
                host.expire_tools_waiter(waiter_id);
            });
        })
        .detach();
        rx
    }

    fn handle_surface_message(&mut self, value: &Value, cx: &mut Context<'_, Self>) {
        match value.get("type").and_then(Value::as_str) {
            Some("webmcp:reset") => {
                self.live_tools = None;
            }
            Some("webmcp:tools_changed") => {
                if let Some(tools) = parse_webmcp_tools_message(value) {
                    self.live_tools = Some(tools);
                    self.flush_tools_waiters();
                }
            }
            Some("webmcp:focus_requested") if self.calls > 0 => {
                cx.emit(WebPanelEvent::FocusRequested);
            }
            _ => {}
        }
    }

    fn expire_tools_waiter(&mut self, waiter_id: u64) {
        if let Some(pos) = self
            .pending_tools_waiters
            .iter()
            .position(|(id, _)| *id == waiter_id)
        {
            let (_, waiter) = self.pending_tools_waiters.remove(pos);
            let _ = waiter.send(self.live_tools.clone());
        }
    }

    fn flush_tools_waiters_up_to(&mut self, max_waiter_id: u64) {
        if self.pending_tools_waiters.is_empty() {
            return;
        }
        let snapshot = self.live_tools.clone();
        let mut remaining = Vec::new();
        for (id, waiter) in std::mem::take(&mut self.pending_tools_waiters) {
            if id <= max_waiter_id {
                let _ = waiter.send(snapshot.clone());
            } else {
                remaining.push((id, waiter));
            }
        }
        self.pending_tools_waiters = remaining;
    }

    fn flush_tools_waiters(&mut self) {
        if self.pending_tools_waiters.is_empty() {
            return;
        }
        let snapshot = self.live_tools.clone();
        for (_, waiter) in std::mem::take(&mut self.pending_tools_waiters) {
            let _ = waiter.send(snapshot.clone());
        }
    }

    fn schedule_tools_waiter_flush(&mut self, cx: &mut Context<'_, Self>) {
        if self.pending_tools_waiters.is_empty() {
            return;
        }
        if self.live_tools.is_some() {
            self.flush_tools_waiters();
            return;
        }
        let max_id = self
            .pending_tools_waiters
            .iter()
            .map(|(id, _)| *id)
            .max()
            .unwrap_or(0);
        // Give module scripts a brief settle window after `load` to register WebMCP tools,
        // without terminating waiters registered after this load completed.
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(200))
                .await;
            let _ = this.update(cx, |host, _| {
                host.flush_tools_waiters_up_to(max_id);
            });
        })
        .detach();
    }

    /// Records whose thread the shared page shows now: `tab` is that thread's desktop tab for
    /// this panel, `None` for no thread (a draft).
    pub fn set_serving_tab(&self, tab: Option<BrowserTabId>, cx: &mut Context<'_, Self>) {
        let changed = self.serving.send_if_modified(|held| {
            let changed = *held != tab;
            *held = tab;
            changed
        });
        // The page is now the new thread's; the others keep what they last saw. Its tab took
        // new facts without a load, so the host must hear of them.
        if changed {
            self.surface
                .update(cx, |surface, cx| surface.invalidate_annotator(cx));
            if self.write_preview_facts() {
                cx.emit(WebPanelEvent::PageChanged);
            }
        }
    }

    /// The page did not load. It is not loaded until a later load succeeds: it gets no bridge
    /// credentials, theme or context, queued tool calls stay queued, and live tools are gone.
    fn load_failed(&mut self, failure: conn_web::PageFailure, cx: &mut Context<'_, Self>) {
        self.page_loaded = false;
        self.live_tools = None;
        self.load_failure = Some(failure);
        cx.notify();
    }

    /// Why the page did not load, while it has not.
    #[must_use]
    pub fn load_failure(&self) -> Option<&conn_web::PageFailure> {
        self.load_failure.as_ref()
    }

    /// The frame the page drew last, so a placeholder can stand in for it elsewhere.
    #[must_use]
    pub fn drawn_frame(&self, cx: &gpui_kit::App) -> Option<Arc<gpui_kit::RenderImage>> {
        self.surface.read(cx).drawn_frame()
    }

    /// Whether the panel shows why its page did not draw.
    #[must_use]
    pub fn shows_failure(&self, cx: &gpui_kit::App) -> bool {
        let surface = self.surface.read(cx);
        self.load_failure.is_some()
            || surface.load_failure().is_some()
            || surface.unavailable_reason().is_some()
    }

    /// Delivers a stamped load report through the surface, as Chromium's callbacks do.
    #[cfg(any(test, feature = "test-support"))]
    pub fn load_report_for_test(&self, signal: conn_web::LoadSignal, cx: &mut Context<'_, Self>) {
        self.surface.update(cx, |surface, cx| {
            let report = surface.load_stamp_for_test().report(signal);
            surface.load_report_for_test(report, cx);
        });
    }

    /// A report stamped now, to deliver later as a late callback would arrive.
    #[cfg(any(test, feature = "test-support"))]
    pub fn stamp_load_report_for_test(
        &self,
        signal: conn_web::LoadSignal,
        cx: &gpui_kit::App,
    ) -> conn_web::LoadReport {
        self.surface.read(cx).load_stamp_for_test().report(signal)
    }

    /// Delivers a report stamped earlier, as a late callback arrives.
    #[cfg(any(test, feature = "test-support"))]
    pub fn deliver_load_report_for_test(
        &self,
        report: conn_web::LoadReport,
        cx: &mut Context<'_, Self>,
    ) {
        self.surface
            .update(cx, |surface, cx| surface.load_report_for_test(report, cx));
    }

    /// The error state shown while the page has not loaded, over the page area.
    fn render_load_failure(&self, cx: &mut Context<'_, Self>) -> Option<gpui_kit::AnyElement> {
        let failure = self.load_failure.as_ref()?;
        let id = &self.panel_id;
        Some(crate::load_error_view::render_load_error(
            crate::load_error_view::LoadErrorIds {
                view: format!("web-panel-load-error-{id}").into(),
                view_ax: format!("web-panel.{id}.load-error").into(),
                view_label: format!("{} failed to load", self.label).into(),
                retry: format!("web-panel-load-error-retry-{id}").into(),
                retry_ax: format!("web-panel.{id}.load-error.retry").into(),
            },
            crate::load_error_view::LoadErrorText {
                message: failure.message(),
                detail: failure.detail(),
                // The configured address Retry loads, without the bridge credentials.
                address: Some(self.resting_url()),
            },
            &self.retry_focus,
            &self.tokens,
            cx.listener(|host, _, _, cx| host.reload(cx)),
        ))
    }

    /// The main frame moved to `url`. Only the serving thread's tab takes it.
    fn address_changed(&mut self, url: &str, cx: &mut Context<'_, Self>) {
        if self.address.as_deref() == Some(url) {
            return;
        }
        self.address = Some(url.to_owned());
        if self.write_preview_facts() {
            cx.emit(WebPanelEvent::PageChanged);
        }
    }

    /// The title of this panel's desktop tabs, which tells agents it is a panel.
    pub fn preview_title(&self) -> &str {
        &self.preview_title
    }

    /// The origin agents may navigate this panel within: the one it was made with.
    pub fn origin(&self) -> Option<String> {
        super::addons::origin_of_url(&self.target_url)
    }

    /// The address the panel shows, without bridge credentials.
    pub fn current_url(&self) -> String {
        public_panel_url(self.address.as_deref().unwrap_or(&self.target_url))
    }

    /// Hands the panel the desktop tabs agents drive it through, with what they may do there.
    /// The panel's page, once it exists, is theirs; tabs no longer listed let go of it.
    pub fn set_preview_handles(
        &mut self,
        handles: Vec<(BrowserTabId, Arc<BrowserHandle>)>,
        policy: PagePolicy,
        cx: &mut Context<'_, Self>,
    ) {
        let policy = PagePolicy {
            origin: self.origin(),
            name: format!("the {} tab", self.preview_title),
            ..policy
        };
        let control = self.surface.read(cx).control();
        for (_, old) in &self.preview_handles {
            if !handles.iter().any(|(_, handle)| Arc::ptr_eq(handle, old)) {
                old.set_control(None);
                old.set_panel_gate(None);
            }
        }
        for (_, handle) in &handles {
            handle.set_policy(policy.clone());
            // Before the page: no request may reach it unchecked.
            handle.set_panel_gate(Some(self.serving.subscribe()));
            let known = self
                .preview_handles
                .iter()
                .any(|(_, old)| Arc::ptr_eq(handle, old));
            if (!known || !self.control_attached) && control.is_some() {
                handle.set_control(control.clone());
            }
        }
        self.preview_handles = handles;
        self.control_attached = control.is_some();
        if self.write_preview_facts() {
            cx.emit(WebPanelEvent::PageChanged);
        }
    }

    /// Makes the panel's page even while it is hidden, for an agent's request.
    pub fn make_page_for_agent(&mut self, cx: &mut Context<'_, Self>) {
        self.surface.update(cx, |surface, cx| {
            surface.make_view_while_hidden(HIDDEN_PAGE_BOUNDS, cx);
        });
    }

    /// Gives the handles the page once it exists, and the panel's address and title.
    fn sync_preview_handles(&mut self, cx: &mut Context<'_, Self>) {
        if !self.control_attached
            && let Some(control) = self.surface.read(cx).control()
        {
            for (_, handle) in &self.preview_handles {
                handle.set_control(Some(control.clone()));
            }
            self.control_attached = true;
        }
        self.write_preview_facts();
    }

    /// The page's address and title go to the tab of the thread it shows. The other threads'
    /// tabs keep their own last facts: the page is not theirs now. Whether that tab's facts
    /// changed.
    fn write_preview_facts(&self) -> bool {
        let Some(serving) = *self.serving.borrow() else {
            return false;
        };
        let Some((_, handle)) = self.preview_handles.iter().find(|(id, _)| *id == serving) else {
            return false;
        };
        handle.set_facts(PageFacts {
            url: self.current_url(),
            title: self.preview_title.clone(),
            ..PageFacts::default()
        })
    }

    #[cfg(all(
        any(test, feature = "test-support"),
        target_os = "macos",
        feature = "panel-api"
    ))]
    pub fn surface_for_test(&self) -> &Entity<IsolatedSurface> {
        &self.surface
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn pending_tool_calls_for_test(&self) -> usize {
        self.pending_tool_calls.len()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn invoked_tools_for_test(&self) -> &[String] {
        &self.invoked_tools_for_test
    }

    /// Stands in for the page posting a WebMCP message (`webmcp:tools_changed`, `webmcp:reset`).
    #[cfg(any(test, feature = "test-support"))]
    pub fn webmcp_message_for_test(&mut self, value: &Value, cx: &mut Context<'_, Self>) {
        self.handle_surface_message(value, cx);
    }

    /// Takes what reached the page since the last call: `"bridge"`, `"theme"`, `"context"`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn take_deliveries_for_test(&self) -> Vec<&'static str> {
        std::mem::take(&mut *self.deliveries_for_test.borrow_mut())
    }

    fn note_delivery(&self, _what: &'static str) {
        #[cfg(any(test, feature = "test-support"))]
        self.deliveries_for_test.borrow_mut().push(_what);
    }

    /// How often [`Self::reload`] reloaded the page.
    #[cfg(any(test, feature = "test-support"))]
    pub fn reloads_for_test(&self) -> usize {
        self.reloads_for_test
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn page_loaded_for_test(&self, cx: &mut Context<'_, Self>) {
        let url = self.target_url.clone();
        self.surface
            .update(cx, |_, cx| cx.emit(SurfaceEvent::PageLoaded { url }));
    }

    /// The address the panel was made with, without bridge credentials: what a thread's tab
    /// shows before the shared page serves it.
    pub fn resting_url(&self) -> String {
        public_panel_url(&self.target_url)
    }

    /// Stands in for the main frame's address changing to `url`, by a load or a `pushState`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn address_changed_for_test(&mut self, url: &str, cx: &mut Context<'_, Self>) {
        self.address_changed(url, cx);
    }

    pub fn set_tokens(&mut self, tokens: Tokens, cx: &mut Context<'_, Self>) {
        self.tokens = tokens.clone();
        #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
        if let Some(toolbar) = &self.laravel_toolbar {
            toolbar.update(cx, |bar, cx| bar.set_tokens(tokens.clone(), cx));
        }
        self.surface
            .update(cx, |surface, cx| surface.set_tokens(tokens, cx));
        if self.page_loaded {
            self.push_theme(cx);
        }
    }

    /// Syncs the active Orbit environment id to the docked debug toolbar (when present).
    pub fn set_environment(&mut self, environment_id: String, cx: &mut Context<'_, Self>) {
        #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
        if let Some(toolbar) = &self.laravel_toolbar {
            toolbar.update(cx, |bar, cx| bar.set_environment(environment_id, cx));
        }
        #[cfg(not(all(feature = "panel-api", feature = "panel-web-toolbar")))]
        let _ = (environment_id, cx);
    }

    /// Refresh the picker and editor after a native assignment without remounting the guest.
    pub fn refresh_mcp_servers(&self, cx: &gpui_kit::App) {
        self.surface
            .read(cx)
            .run_js("window.dispatchEvent(new Event('conn-mcp-servers-changed'))");
    }

    pub fn set_context(&mut self, context: WebPanelContext, cx: &mut Context<'_, Self>) {
        if self.context == context {
            return;
        }
        #[cfg(feature = "panel-api")]
        if let Some(nodes) = self.bridge.as_ref().and_then(|b| b.nodes.as_ref()) {
            nodes.revoke("Panel context changed");
        }
        #[cfg(feature = "panel-api")]
        if let Some(bridge) = &self.bridge {
            bridge.set_requests_scope(context.requests_scope.as_ref());
        }
        #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
        if let Some(toolbar) = &self.laravel_toolbar {
            let tab_key = api_toolbar_tab_key(&context);
            let root = context.workspace_root.clone().map(std::path::PathBuf::from);
            toolbar.update(cx, |bar, cx| {
                bar.set_tab_key(&tab_key, cx);
                bar.set_project_root(root, cx);
            });
            let visible = toolbar.read(cx).is_visible();
            if self.toolbar_visible != visible {
                self.toolbar_visible = visible;
                cx.notify();
            }
        }
        // The viewed conversation invalidates an old hit but never owns the panel's source.
        self.surface
            .update(cx, |surface, cx| surface.invalidate_annotator(cx));
        self.context = context;
        if self.page_loaded {
            self.push_context(cx);
        }
    }

    /// The context the page last received (or will receive) in `setContext`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn context_for_test(&self) -> &WebPanelContext {
        &self.context
    }

    /// The bridge address and token, as the page receives them in `setBridge`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn bridge_for_test(&self) -> Option<(String, String)> {
        self.bridge
            .as_ref()
            .map(|bridge| (bridge.url(), bridge.token().to_owned()))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_test_page(&mut self, page: Arc<dyn Cdp>) {
        self.test_page = Some(page);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn surface_weak(&self) -> gpui_kit::WeakEntity<IsolatedSurface> {
        self.surface.downgrade()
    }

    #[cfg(all(any(test, feature = "test-support"), feature = "panel-api"))]
    pub fn nodes_relay_for_test(&self) -> Option<crate::nodes_relay::Relay> {
        self.bridge.as_ref().and_then(|b| b.nodes.clone())
    }

    /// Remove agent control immediately. Only a page that has used its saved requests keeps its
    /// surface and bridge until it acknowledges its last write; other panels close at once.
    pub fn tab_closed(&mut self, cx: &mut Context<'_, Self>) {
        self.tab_open = false;
        self.detach_preview();
        let Some(bridge) = self.bridge.take() else {
            return;
        };
        #[cfg(feature = "panel-api")]
        if let Some(closing) = bridge.begin_requests_close()
            && let Some(cdp) = self.tool_cdp(cx)
        {
            let flush = cdp.send(
                "Runtime.evaluate",
                json!({
                    "expression": "window.__connPanel?.flushSavedRequests?.()",
                    "awaitPromise": true,
                    "returnByValue": true
                }),
            );
            let surface = self.surface.clone();
            let timeout = cx.background_executor().timer(Duration::from_secs(2));
            cx.spawn(async move |_, _| {
                match futures::future::select(flush, timeout).await {
                    futures::future::Either::Left((Ok(reply), _))
                        if reply.pointer("/result/value") == Some(&Value::Bool(true)) => {}
                    _ => log::warn!("panel closed without acknowledging its saved requests"),
                }
                drop((surface, bridge, closing));
            })
            .detach();
        }
        #[cfg(not(feature = "panel-api"))]
        let _ = (bridge, cx);
    }

    fn detach_preview(&mut self) {
        self.serving.send_replace(None);
        for (_, handle) in self.preview_handles.drain(..) {
            handle.set_control(None);
            handle.set_panel_gate(None);
        }
    }

    #[cfg(feature = "panel-mcp")]
    pub fn bind_mcp_editor(
        &self,
        scope: &super::web_bridge::McpEditorScope,
        linked: bool,
        owner_environment: Option<&str>,
    ) {
        if let Some(bridge) = &self.bridge {
            bridge.set_mcp_context(&self.context, scope, linked, owner_environment);
        }
    }

    /// Whether the panel's page is shown.
    #[must_use]
    pub fn is_visible(&self, cx: &gpui_kit::App) -> bool {
        self.surface.read(cx).is_visible()
    }

    pub fn set_visible(&mut self, visible: bool, cx: &mut Context<'_, Self>) {
        #[cfg(feature = "panel-mcp")]
        if let Some(bridge) = &self.bridge {
            bridge.set_mcp_editor_visible(visible);
        }
        if visible {
            self.last_used = std::time::Instant::now();
        }
        self.surface
            .update(cx, |surface, cx| surface.set_visible(visible, cx));
    }

    /// Reloads the web panel's configured address and re-pushes theme/context once it finishes
    /// loading. A load error stays shown until the page answers; callbacks of the load before
    /// this one no longer count. This is also the error state's Retry.
    pub fn reload(&mut self, cx: &mut Context<'_, Self>) {
        #[cfg(any(test, feature = "test-support"))]
        {
            self.reloads_for_test += 1;
        }
        self.page_loaded = false;
        self.live_tools = None;
        self.surface
            .update(cx, |surface, cx| surface.reload_page(cx));
    }

    /// Invokes `window.__connPanel.handleToolCall(tool, args)` via CDP `Runtime.evaluate`
    /// (`awaitPromise: true, returnByValue: true`) with a bounded timeout.
    ///
    /// If the offscreen surface is still loading its initial `PageLoaded`, the call is queued
    /// cleanly and dispatched as soon as the page finishes loading (bounded by
    /// `PAGE_LOAD_WAIT_TIMEOUT`).
    /// With
    /// [`ToolCallContextScope::Bound`], a call queued for a cold page runs only if the thread and
    /// project are unchanged when it loads.
    pub fn invoke_tool_with(
        &mut self,
        tool: &str,
        args: Value,
        timeout: Duration,
        context_scope: ToolCallContextScope,
        cx: &mut Context<'_, Self>,
    ) -> oneshot::Receiver<Result<Value, String>> {
        #[cfg(any(test, feature = "test-support"))]
        self.invoked_tools_for_test.push(tool.to_owned());
        let result = self.start_tool_call(tool, args, timeout, context_scope, cx);
        self.calls += 1;
        let (tx, rx) = oneshot::channel();
        cx.spawn(async move |host, cx| {
            let result = result
                .await
                .unwrap_or_else(|_| Err("Panel tool call cancelled.".into()));
            let _ = host.update(cx, |page, cx| {
                page.calls -= 1;
                if page.calls == 0 {
                    cx.emit(WebPanelEvent::CallsFinished);
                }
            });
            let _ = tx.send(result);
        })
        .detach();
        rx
    }

    /// Records whether the panel has a tab open in its thread. An open panel that is hidden
    /// keeps its page; only a host without a tab is disposable.
    pub fn set_tab_open(&mut self, open: bool) {
        self.tab_open = open;
    }

    /// Whether the panel has a tab open in its thread.
    #[must_use]
    pub fn tab_open(&self) -> bool {
        self.tab_open
    }

    pub fn last_use(&self) -> std::time::Instant {
        self.preview_handles
            .iter()
            .filter_map(|(_, handle)| handle.last_panel_call())
            .fold(self.last_used, std::cmp::max)
    }

    pub fn busy(&self) -> bool {
        self.calls != 0
            || !self.pending_tools_waiters.is_empty()
            || self
                .preview_handles
                .iter()
                .any(|(_, handle)| handle.panel_busy())
    }

    fn start_tool_call(
        &mut self,
        tool: &str,
        args: Value,
        timeout: Duration,
        context_scope: ToolCallContextScope,
        cx: &mut Context<'_, Self>,
    ) -> oneshot::Receiver<Result<Value, String>> {
        if self.page_loaded {
            if let Some(cdp) = self.tool_cdp(cx) {
                let expected_origin = super::addons::origin_of_url(&self.target_url);
                return evaluate_tool_call_on_cdp(
                    cdp,
                    tool,
                    &args,
                    Some(&self.webmcp_invoke_key),
                    expected_origin.as_deref(),
                    timeout,
                );
            }
            let (tx, rx) = oneshot::channel();
            let _ = tx.send(Err("Web panel surface is not ready yet.".to_owned()));
            return rx;
        }
        if let Some(reason) = self.page_unavailable_reason(cx) {
            let (tx, rx) = oneshot::channel();
            let _ = tx.send(Err(format!("Web panel surface is unavailable: {reason}")));
            return rx;
        }

        let (tx, rx) = oneshot::channel();
        let id = self.next_tool_call_id;
        self.next_tool_call_id = self.next_tool_call_id.wrapping_add(1);
        self.pending_tool_calls.push(PendingToolCall {
            id,
            tool: tool.to_owned(),
            args,
            timeout,
            context: (context_scope == ToolCallContextScope::Bound).then(|| self.context.clone()),
            reply: tx,
        });
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(PAGE_LOAD_WAIT_TIMEOUT).await;
            let _ = this.update(cx, |host, cx| {
                if let Some(pos) = host.pending_tool_calls.iter().position(|c| c.id == id) {
                    let pending = host.pending_tool_calls.remove(pos);
                    let message = host.surface.read(cx).unavailable_reason().map_or_else(
                        || {
                            format!(
                                "Web panel did not finish loading within {}s.",
                                PAGE_LOAD_WAIT_TIMEOUT.as_secs()
                            )
                        },
                        |reason| format!("Web panel surface is unavailable: {reason}"),
                    );
                    let _ = pending.reply.send(Err(message));
                }
            });
        })
        .detach();
        rx
    }

    /// Tells the page, one way, that `tool` failed before Conn called it. Only a page this Mac's
    /// bridge serves receives it; a cold page gets it once it loads, in the same thread and
    /// project only. Nothing is retried and no tool runs.
    pub fn report_tool_error(&mut self, tool: &str, message: &str, cx: &mut Context<'_, Self>) {
        if self.page_loaded {
            self.deliver_tool_error(tool, message, cx);
            return;
        }
        if self.pending_notices.len() < MAX_PENDING_NOTICES {
            self.pending_notices.push(PendingNotice {
                tool: tool.to_owned(),
                message: message.to_owned(),
                context: self.context.clone(),
            });
        }
    }

    fn flush_pending_notices(&mut self, cx: &mut Context<'_, Self>) {
        for notice in std::mem::take(&mut self.pending_notices) {
            if queued_call_context_holds(Some(&notice.context), &self.context).is_ok() {
                self.deliver_tool_error(&notice.tool, &notice.message, cx);
            }
        }
    }

    fn deliver_tool_error(&self, tool: &str, message: &str, cx: &Context<'_, Self>) {
        let local_origin = self
            .bridge
            .as_ref()
            .and_then(|bridge| super::addons::origin_of_url(&bridge.url()));
        let Some(loaded_url) = self.address.as_deref() else {
            return;
        };
        if let Some(code) = build_local_tool_error_js(
            self.bridge_origin.as_deref(),
            local_origin.as_deref(),
            loaded_url,
            tool,
            message,
        ) {
            self.surface.read(cx).run_js(&code);
        }
    }

    fn page_unavailable_reason(&self, cx: &gpui_kit::App) -> Option<String> {
        #[cfg(any(test, feature = "test-support"))]
        if self.test_page.is_some() {
            return None;
        }
        self.surface.read(cx).unavailable_reason()
    }

    fn tool_cdp(&self, cx: &gpui_kit::App) -> Option<Arc<dyn Cdp>> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(cdp) = &self.test_page {
            return Some(cdp.clone());
        }
        self.surface
            .read(cx)
            .cdp()
            .map(|cdp| Arc::new(crate::preview_host::CefCdp(cdp)) as Arc<dyn Cdp>)
    }

    fn flush_pending_tool_calls(&mut self, cx: &mut Context<'_, Self>) {
        if self.pending_tool_calls.is_empty() {
            return;
        }
        let pending = std::mem::take(&mut self.pending_tool_calls);
        let cdp = self.tool_cdp(cx);
        let expected_origin = super::addons::origin_of_url(&self.target_url);
        let invoke_key = self.webmcp_invoke_key.clone();
        let mut ready = Vec::with_capacity(pending.len());
        for call in pending {
            let Some(cdp) = cdp.clone() else {
                let _ = call
                    .reply
                    .send(Err("Web panel surface is not ready yet.".to_owned()));
                continue;
            };
            if let Err(error) = queued_call_context_holds(call.context.as_ref(), &self.context) {
                let _ = call.reply.send(Err(error));
                continue;
            }
            ready.push((cdp, call));
        }
        if ready.is_empty() {
            return;
        }
        // Drain cold-queued tool calls strictly in FIFO order so prerequisite state transitions
        // (such as `open_inbox` before `get_pr_state`) complete before subsequent calls dispatch.
        conn_ui::RT.spawn(async move {
            for (cdp, call) in ready {
                let eval_rx = evaluate_tool_call_on_cdp(
                    cdp,
                    &call.tool,
                    &call.args,
                    Some(&invoke_key),
                    expected_origin.as_deref(),
                    call.timeout,
                );
                let outcome = match eval_rx.await {
                    Ok(res) => res,
                    Err(_) => Err("Panel tool call cancelled.".to_owned()),
                };
                let _ = call.reply.send(outcome);
            }
        });
    }

    fn push_bridge(&self, loaded_url: &str, cx: &Context<'_, Self>) {
        if !self.attach_bridge_credentials {
            return;
        }
        let Some(bridge) = self.bridge.as_ref() else {
            return;
        };
        let payload = json!({
            "url": bridge.url(),
            "token": bridge.token(),
        });
        if let Some(code) =
            build_bridge_delivery_js(self.bridge_origin.as_deref(), loaded_url, &payload)
        {
            self.note_delivery("bridge");
            self.surface.read(cx).run_js(&code);
        }
    }

    fn push_theme(&self, cx: &Context<'_, Self>) {
        let payload = theme_payload(&self.tokens);
        if let Some(code) = build_panel_call_js("theme", "setTheme", &payload) {
            self.note_delivery("theme");
            self.surface.read(cx).run_js(&code);
        }
    }

    fn push_context(&self, cx: &Context<'_, Self>) {
        if let Ok(payload) = serde_json::to_value(&self.context)
            && let Some(code) = build_panel_call_js("context", "setContext", &payload)
        {
            self.note_delivery("context");
            self.surface.read(cx).run_js(&code);
        }
    }
}

#[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
fn api_toolbar_tab_key(context: &WebPanelContext) -> String {
    let key = context
        .requests_scope
        .as_ref()
        .map(conn_api_client::store::ApiProjectScope::key)
        .or(context.project_id.as_deref())
        .unwrap_or(context.owner_key.as_str());
    format!("api:{key}")
}

impl Render for WebPanelHost {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let load_failure = self.render_load_failure(cx);
        #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
        if let (Some(toolbar), Some(area)) = (&self.laravel_toolbar, &self.toolbar_area) {
            let bar = toolbar.read(cx).is_visible().then(|| toolbar.clone());
            let area = area.clone();
            return v_flex()
                .relative()
                .size_full()
                .child(
                    div()
                        .relative()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .child(self.surface.clone())
                        .children(load_failure),
                )
                .children(bar)
                .child(
                    gpui_kit::canvas(
                        move |bounds, _window, _cx| {
                            area.set(Some(conn_web::Rect {
                                x: f32::from(bounds.origin.x),
                                y: f32::from(bounds.origin.y),
                                width: f32::from(bounds.size.width),
                                height: (f32::from(bounds.size.height) - 48.0).max(0.0),
                            }));
                        },
                        |_, (), _, _| {},
                    )
                    .absolute()
                    .size_full(),
                )
                .into_any_element();
        }
        div()
            .relative()
            .size_full()
            .child(self.surface.clone())
            .children(load_failure)
            .into_any_element()
    }
}

#[path = "web_panel_network_policy.rs"]
pub mod network_policy;
pub use network_policy::{PanelNetworkPolicy, PanelRequestKind};

#[cfg(all(test, feature = "panel-api", feature = "panel-web-toolbar"))]
#[path = "web_panel_requests_tests.rs"]
mod requests_toolbar_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// Static panels its own bridge serves open in several threads at once, or stay parked, each
    /// in a memory-only profile of its own; a panel at a stable origin, or not mounted yet
    /// (`None == None` is no static page), keeps its persistent profile by id.
    #[test]
    fn static_panels_never_share_a_profile_across_threads() {
        use conn_web::host_runtime::profile_selector;
        use conn_web_proto::ProfileSelector;
        let bridge = "http://127.0.0.1:4310/";
        let served = PanelNetworkPolicy::new(Some(bridge), Some(bridge));
        let (first, second) = std::thread::scope(|scope| {
            let a = scope.spawn(|| panel_profile(&served, "notes"));
            let b = scope.spawn(|| panel_profile(&served, "notes"));
            (a.join().expect("a"), b.join().expect("b"))
        });
        let parked = panel_profile(&served, "notes");
        assert!(matches!(first, conn_web::BrowserProfile::Ephemeral(_)));
        assert_ne!(first, second, "concurrent static panels");
        assert_ne!(first, parked, "a parked static panel");
        assert_ne!(second, parked);
        for profile in [&first, &second, &parked] {
            assert_eq!(profile_selector(profile), ProfileSelector::Ephemeral);
        }
        let stable = PanelNetworkPolicy::new(Some("https://orbit.test"), Some(bridge));
        let unmounted = PanelNetworkPolicy::new(None, None);
        for policy in [&stable, &unmounted] {
            assert_eq!(
                panel_profile(policy, "orbit"),
                conn_web::BrowserProfile::panel("orbit")
            );
            assert_eq!(
                profile_selector(&panel_profile(policy, "orbit")),
                ProfileSelector::Persistent {
                    name: "orbit".into()
                }
            );
        }
    }

    /// A panel whose own browser profile cannot be made shows why, and no view is asked for in
    /// any other profile, the shared Browser profile included. Chromium is a stand-in here: it
    /// fails each profile it is asked to open, as a profile folder that cannot be created does.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_panel_whose_profile_cannot_open_shows_the_failure_and_opens_no_shared_view() {
        use crate::isolated_surface::TestViewOpener;
        use conn_web::{BrowserProfile, WebError};
        use gpui_kit::test::TestWindowExt as _;
        use std::cell::RefCell;
        use std::rc::Rc;

        let asked = Rc::new(RefCell::new(Vec::<BrowserProfile>::new()));
        let recorder = asked.clone();
        let mut ctx = crate::shots::context();
        let tokens = crate::shots::tokens_for("dark-ocean");
        ctx.update(|cx| {
            cx.set_global(TestViewOpener(Rc::new(move |profile, _| {
                recorder.borrow_mut().push(profile.clone());
                Err(WebError::Profile("the disk is read-only".to_owned()))
            })));
        });
        let host_tokens = tokens.clone();
        let (window, host) = crate::shots::open(&mut ctx, &tokens, (480.0, 320.0), move |w, cx| {
            let config = WebPanelConfig {
                id: "probe".to_owned(),
                label: "Probe".to_owned(),
                external_url: Some("http://127.0.0.1:5199".to_owned()),
                is_preview_route: false,
                static_root: None,
                capabilities: Vec::new(),
                registered_origins: HashSet::new(),
                requests_store: None,
                orbit_route: None,
            };
            let context = WebPanelContext {
                #[cfg(feature = "panel-api")]
                requests_scope: None,
                owner_key: "env:thread".to_owned(),
                environment_id: None,
                thread_id: Some("thread".to_owned()),
                project_id: None,
                workspace_root: None,
                settings: None,
                mcp: Default::default(),
            };
            WebPanelHost::new(
                config,
                host_tokens,
                context,
                conn_ui::chrome::CardClip::default(),
                w,
                cx,
            )
        });
        for _ in 0..3 {
            ctx.update_window(window, |_, w, cx| w.render_frame(cx))
                .expect("render");
        }

        assert_eq!(
            *asked.borrow(),
            vec![BrowserProfile::panel("probe")],
            "one view was asked for, in the panel's own profile only"
        );
        let (surface_reason, host_reason, has_view) = ctx.update(|cx| {
            let host = host.read(cx);
            let surface = host.surface.read(cx);
            (
                surface.unavailable_reason(),
                host.page_unavailable_reason(cx),
                surface.has_view(),
            )
        });
        assert!(!has_view, "no view opened");
        let reason = surface_reason.expect("the panel says why it is empty");
        assert!(
            reason.contains("private browser storage") && reason.contains("the disk is read-only"),
            "{reason}"
        );
        assert_eq!(host_reason.as_deref(), Some(reason.as_str()));
    }

    /// The two failure states stay apart. A profile that cannot open keeps its own message: no
    /// view exists, so there is no page load to fail and no load error or Retry shows. A page load
    /// failure needs a view. Neither delivers bridge credentials, theme or context, and neither
    /// releases a tool call into a page.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_profile_failure_keeps_its_message_and_shows_no_load_error_or_retry() {
        use crate::isolated_surface::TestViewOpener;
        use conn_web::WebError;
        use gpui_kit::test::TestWindowExt as _;
        use std::rc::Rc;

        let mut ctx = crate::shots::context();
        let tokens = crate::shots::tokens_for("dark-ocean");
        ctx.update(|cx| {
            cx.set_global(TestViewOpener(Rc::new(|_, _| {
                Err(WebError::Profile("the disk is read-only".to_owned()))
            })));
        });
        let host_tokens = tokens.clone();
        let (window, host) = crate::shots::open(&mut ctx, &tokens, (480.0, 320.0), move |w, cx| {
            let config = WebPanelConfig {
                id: "probe".to_owned(),
                label: "Probe".to_owned(),
                external_url: Some("http://127.0.0.1:5199".to_owned()),
                is_preview_route: false,
                static_root: None,
                capabilities: Vec::new(),
                registered_origins: HashSet::new(),
                requests_store: None,
                orbit_route: None,
            };
            WebPanelHost::new(
                config,
                host_tokens,
                WebPanelContext::default(),
                conn_ui::chrome::CardClip::default(),
                w,
                cx,
            )
        });
        for _ in 0..3 {
            ctx.update_window(window, |_, w, cx| w.render_frame(cx))
                .expect("render");
        }
        let shown = ctx
            .update_window(window, |_, w, cx| {
                w.render_frame(cx);
                (
                    w.try_find("web-panel-load-error-probe").is_some(),
                    w.try_find("web-panel-load-error-retry-probe").is_some(),
                )
            })
            .expect("render");
        assert_eq!(
            shown,
            (false, false),
            "no load error or Retry over a profile failure"
        );
        let mut reply = ctx.update(|cx| {
            host.update(cx, |host, cx| {
                assert!(host.load_failure().is_none());
                assert!(
                    host.surface
                        .read(cx)
                        .unavailable_reason()
                        .is_some_and(|why| why.contains("private browser storage")),
                    "the profile failure keeps its message"
                );
                host.invoke_tool_with(
                    "ping",
                    Value::Null,
                    Duration::from_secs(30),
                    ToolCallContextScope::Any,
                    cx,
                )
            })
        });
        ctx.run_until_parked();
        let answer = reply.try_recv().ok();
        assert!(
            matches!(&answer, Some(Err(why)) if why.contains("private browser storage")),
            "the call is refused with the profile failure, never run: {answer:?}"
        );
        ctx.update(|cx| {
            let host = host.read(cx);
            assert_eq!(host.pending_tool_calls_for_test(), 0);
            assert_eq!(host.take_deliveries_for_test(), Vec::<&str>::new());
        });
    }

    /// A web panel's view is asked for with the panel's own network policy, from its first
    /// request: its exact mounted origin, and nothing at another loopback port or host. Every other
    /// surface (an embedded document here; Browser tabs make their views without a surface) is
    /// asked for with no policy at all, so its page loads as it always did.
    #[cfg(target_os = "macos")]
    #[test]
    fn only_a_panel_view_is_made_with_the_panel_network_policy() {
        use crate::isolated_surface::{IsolatedSurface, SurfaceRequestPolicy, TestViewOpener};
        use conn_web::{RequestKind, WebError};
        use gpui_kit::test::TestWindowExt as _;
        use std::cell::RefCell;
        use std::rc::Rc;

        let asked = Rc::new(RefCell::new(Vec::<SurfaceRequestPolicy>::new()));
        let recorder = asked.clone();
        let mut ctx = crate::shots::context();
        let tokens = crate::shots::tokens_for("dark-ocean");
        ctx.update(|cx| {
            cx.set_global(TestViewOpener(Rc::new(move |_, policy| {
                recorder.borrow_mut().push(policy.clone());
                Err(WebError::Profile("stand-in".to_owned()))
            })));
        });
        let host_tokens = tokens.clone();
        let (window, _host) =
            crate::shots::open(&mut ctx, &tokens, (480.0, 320.0), move |w, cx| {
                let config = WebPanelConfig {
                    id: "probe".to_owned(),
                    label: "Probe".to_owned(),
                    external_url: Some("http://127.0.0.1:5199/app".to_owned()),
                    is_preview_route: false,
                    static_root: None,
                    capabilities: Vec::new(),
                    registered_origins: HashSet::new(),
                    requests_store: None,
                    orbit_route: None,
                };
                WebPanelHost::new(
                    config,
                    host_tokens,
                    WebPanelContext::default(),
                    conn_ui::chrome::CardClip::default(),
                    w,
                    cx,
                )
            });
        for _ in 0..3 {
            ctx.update_window(window, |_, w, cx| w.render_frame(cx))
                .expect("render");
        }
        let panel = asked
            .borrow()
            .first()
            .cloned()
            .expect("the panel asked for a view")
            .expect("the panel view carries a policy");
        assert!(panel.allows(RequestKind::Navigation, "http://127.0.0.1:5199/route"));
        assert!(panel.allows(RequestKind::Subresource, "http://127.0.0.1:5199/a.js"));
        for (kind, url) in [
            (RequestKind::Fetch, "http://127.0.0.1:5200/api"),
            (RequestKind::Subresource, "https://cdn.example.test/a.js"),
            (RequestKind::WebSocket, "ws://127.0.0.1:5200/"),
            (RequestKind::Navigation, "http://localhost:5199/"),
            (RequestKind::Popup, "http://127.0.0.1:5199/"),
        ] {
            assert!(!panel.allows(kind, url), "{kind:?} {url}");
        }

        asked.borrow_mut().clear();
        let doc_tokens = tokens.clone();
        let (doc_window, _doc) =
            crate::shots::open(&mut ctx, &tokens, (480.0, 320.0), move |w, cx| {
                IsolatedSurface::new(
                    |_| "<!doctype html><p>doc</p>".to_owned(),
                    "doc",
                    "Doc",
                    doc_tokens,
                    w,
                    cx,
                )
            });
        for _ in 0..3 {
            ctx.update_window(doc_window, |_, w, cx| w.render_frame(cx))
                .expect("render");
        }
        let asked = asked.borrow();
        assert!(!asked.is_empty(), "the document asked for a view");
        assert!(
            asked.iter().all(Option::is_none),
            "a surface that is not a panel is never held to a policy"
        );
    }

    #[test]
    fn tool_error_notices_reach_only_the_local_panel_and_carry_no_details() {
        let local = Some("http://127.0.0.1:41234");
        let message = "Conn could not prepare this MCP request.";
        let Some(js) = build_local_tool_error_js(
            local,
            local,
            "http://127.0.0.1:41234/index.html",
            "call_tool",
            message,
        ) else {
            panic!("the local panel gets the notice");
        };
        assert!(js.starts_with("if(location.origin===\"http://127.0.0.1:41234\")"));
        assert!(js.contains("window.__connPanel.reportToolError(p)"));
        assert!(
            js.contains("type:\"toolError\""),
            "queued before the page boots"
        );
        assert!(
            js.contains(
                r#"{"message":"Conn could not prepare this MCP request.","tool":"call_tool"}"#
            ) || js.contains(
                r#"{"tool":"call_tool","message":"Conn could not prepare this MCP request."}"#
            )
        );
        assert!(!js.contains("handleToolCall"), "one way: no tool runs");
        assert!(
            build_local_tool_error_js(local, local, "https://evil.example/", "call_tool", message)
                .is_none(),
            "navigated away"
        );
        assert!(
            build_local_tool_error_js(
                Some("https://elsewhere.test"),
                local,
                "http://127.0.0.1:41234/",
                "call_tool",
                message
            )
            .is_none(),
            "a remote panel never gets it"
        );
    }

    #[test]
    fn a_bound_queued_call_runs_only_in_its_own_thread_and_project() {
        let context = |thread: &str, project: &str| WebPanelContext {
            owner_key: format!("env:{thread}"),
            environment_id: None,
            thread_id: Some(thread.to_owned()),
            project_id: Some(project.to_owned()),
            workspace_root: Some(format!("/work/{project}")),
            #[cfg(feature = "panel-api")]
            requests_scope: None,
            settings: None,
            mcp: Default::default(),
        };
        let original = context("t1", "p1");
        assert!(queued_call_context_holds(None, &context("t2", "p2")).is_ok());
        assert!(queued_call_context_holds(Some(&original), &original).is_ok());
        assert!(queued_call_context_holds(Some(&original), &context("t2", "p1")).is_err());
        assert!(queued_call_context_holds(Some(&original), &context("t1", "p2")).is_err());
    }

    #[test]
    fn theme_payload_includes_all_required_conn_css_variables() {
        let Some(dark_theme) = conn_theme::theme_by_id("dark-ocean") else {
            panic!("dark-ocean built-in theme must exist");
        };
        let dark_tokens = Tokens::derive(&dark_theme);
        let dark_payload = theme_payload(&dark_tokens);

        assert_eq!(
            dark_payload.get("appearance").and_then(Value::as_str),
            Some("dark"),
            "dark-ocean maps to dark appearance"
        );
        let Some(vars) = dark_payload.get("vars").and_then(Value::as_object) else {
            panic!("theme payload must include a vars object");
        };

        let required = [
            "--background",
            "--foreground",
            "--muted",
            "--muted-foreground",
            "--card",
            "--popover",
            "--secondary",
            "--border",
            "--ring",
            "--primary",
            "--primary-foreground",
            "--accent",
            "--accent-foreground",
            "--destructive",
            "--success",
            "--warning",
            "--code-background",
            "--radius",
            "--control-radius",
            "--shell-divider",
        ];
        for key in required {
            let value = vars.get(key).and_then(Value::as_str);
            assert!(
                value.is_some_and(|v| !v.is_empty()),
                "CSS variable {key} must be present and non-empty"
            );
        }
        assert_eq!(
            vars.get("--background").and_then(Value::as_str),
            Some("#161a1e"),
            "dark-ocean panel background matches shell_card"
        );
        assert_eq!(
            vars.get("--radius").and_then(Value::as_str),
            Some("0.5rem"),
            "radius matches Conn default"
        );

        let Some(light_theme) = conn_theme::theme_by_id("t3-code-light") else {
            panic!("t3-code-light built-in theme must exist");
        };
        let light_payload = theme_payload(&Tokens::derive(&light_theme));
        assert_eq!(
            light_payload.get("appearance").and_then(Value::as_str),
            Some("light"),
            "light theme maps to light appearance"
        );
    }

    /// `openPullRequestCode` must name the sending panel's environment, so the page gets it
    /// explicitly in `setContext`, never as something to parse out of the opaque owner key.
    #[test]
    fn open_pull_request_code_environment_id_reaches_the_page_context() {
        let context = WebPanelContext {
            owner_key: "env-1:thread-42".to_owned(),
            environment_id: Some("env-1".to_owned()),
            thread_id: Some("thread-42".to_owned()),
            ..WebPanelContext::default()
        };
        let payload = serde_json::to_value(&context).expect("context serializes");
        assert_eq!(payload["environmentId"], json!("env-1"));
        assert_eq!(payload["ownerKey"], json!("env-1:thread-42"));
        let Some(js) = build_panel_call_js("context", "setContext", &payload) else {
            panic!("JS call should serialize");
        };
        assert!(js.contains("\"environmentId\":\"env-1\""), "{js}");

        // With no known environment the page gets an explicit null: nothing to guess from.
        let unknown = WebPanelContext {
            owner_key: "env-1:thread-42".to_owned(),
            ..WebPanelContext::default()
        };
        let payload = serde_json::to_value(&unknown).expect("context serializes");
        assert_eq!(
            payload.get("environmentId"),
            Some(&Value::Null),
            "present and null, never derived from the owner key"
        );
    }

    #[test]
    fn build_panel_call_js_handles_direct_and_pending_queue() {
        let payload = json!({ "ownerKey": "env-1:thread-42" });
        let Some(js) = build_panel_call_js("context", "setContext", &payload) else {
            panic!("JS call should serialize");
        };
        assert!(
            js.contains("window.__connPanel.setContext(p)"),
            "calls window.__connPanel.setContext when ready"
        );
        assert!(
            js.contains("window.__connPanelPending"),
            "queues onto __connPanelPending before script boot"
        );
        assert!(
            js.contains("\"ownerKey\":\"env-1:thread-42\""),
            "embeds serialized JSON payload"
        );
    }

    #[test]
    fn build_tool_call_js_invokes_webmcp_first_and_falls_back_to_handle_tool_call() {
        let js = build_tool_call_js(
            "api_request",
            &json!({ "url": "http://127.0.0.1:8080/health", "method": "GET" }),
            Some("__connWebMcpInvoke_test"),
            Some("http://127.0.0.1:43210"),
        )
        .expect("tool call JS should build");
        assert!(js.contains("__connWebMcpInvoke_test"));
        assert!(js.contains("http://127.0.0.1:43210"));
        assert!(js.contains("Panel origin mismatch"));
        assert!(js.contains("Unknown WebMCP tool:"));
        assert!(js.contains("window.__connPanel.handleToolCall"));
        assert!(js.contains("\"api_request\""));
        assert!(js.contains("http://127.0.0.1:8080/health"));
    }

    #[test]
    fn webmcp_bootstrap_pins_origin_and_installs_model_context() {
        let js = build_webmcp_bootstrap_js(
            "http://127.0.0.1:43210",
            "__conn_webmcp_abc:",
            "__connWebMcpInvoke_xyz",
        );
        assert!(js.contains("window !== window.top || location.origin !== expectedOrigin"));
        assert!(js.contains("console.debug.bind(console)"));
        assert!(js.contains("http://127.0.0.1:43210"));
        assert!(js.contains("\"modelContext\""));
        assert!(js.contains("registerTool"));
        assert!(js.contains("unregisterTool"));
        assert!(js.contains("provideContext"));
        assert!(js.contains("clearContext"));
        assert!(js.contains("requestUserInteraction"));
        assert!(js.contains("webmcp:tools_changed"));
        assert!(js.contains("webmcp:focus_requested"));
        assert!(js.contains("webmcp:reset"));
    }

    #[test]
    fn parse_webmcp_tools_message_validates_dedupes_filters_annotations_and_caps_size() {
        let long_name = "a".repeat(MAX_WEBMCP_TOOL_NAME_LEN + 1);
        let parsed = parse_webmcp_tools_message(&json!({
            "type": "webmcp:tools_changed",
            "tools": [
                {
                    "name": " list_tasks ",
                    "description": " List all tasks ",
                    "inputSchema": { "type": "object", "properties": {} },
                    "annotations": { "readOnlyHint": true, "forgedKey": "dropped" }
                },
                {
                    "name": "list_tasks",
                    "description": "Duplicate ignored"
                },
                {
                    "name": "   ",
                    "description": "Empty name ignored"
                },
                {
                    "name": long_name,
                    "description": "Overlong name ignored"
                },
                {
                    "name": "open_task",
                    "inputSchema": "not-an-object",
                    "annotations": { "unknownOnly": true }
                }
            ]
        }))
        .expect("valid tools payload");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].name, "list_tasks");
        assert_eq!(parsed[0].description, "List all tasks");
        assert_eq!(parsed[0].annotations, Some(json!({ "readOnlyHint": true })));
        assert_eq!(parsed[1].name, "open_task");
        assert_eq!(
            parsed[1].input_schema,
            json!({ "type": "object", "properties": {} })
        );
        assert_eq!(parsed[1].annotations, None);

        let too_many: Vec<Value> = (0..100)
            .map(|idx| json!({ "name": format!("tool_{idx}") }))
            .collect();
        let capped = parse_webmcp_tools_message(&json!({ "tools": too_many }))
            .expect("capped tools payload");
        assert_eq!(capped.len(), MAX_WEBMCP_TOOLS);

        let oversized = json!({
            "type": "webmcp:tools_changed",
            "tools": [{
                "name": "huge",
                "description": "x".repeat(MAX_WEBMCP_CATALOG_BYTES + 64)
            }]
        });
        assert_eq!(
            parse_webmcp_tools_message(&oversized),
            None,
            "oversized catalog payload must be rejected in Rust"
        );
    }

    #[test]
    fn webmcp_bootstrap_and_dispatch_js_runtime_semantics() {
        let mut candidates: Vec<std::path::PathBuf> = vec!["node".into(), "bun".into()];
        if let Some(home) = std::env::var_os("HOME") {
            candidates.push(std::path::PathBuf::from(home).join(".cache/conn-gpui/bin/bun"));
        }
        let Some(node) = candidates.into_iter().find(|bin| {
            std::process::Command::new(bin)
                .arg("--version")
                .output()
                .is_ok_and(|o| o.status.success())
        }) else {
            return;
        };
        let bootstrap = build_webmcp_bootstrap_js(
            "http://127.0.0.1:43210",
            "__conn_webmcp_test:",
            "__connWebMcpInvoke_test",
        );
        let call_known = build_tool_call_js(
            "alpha",
            &json!({ "n": 42 }),
            Some("__connWebMcpInvoke_test"),
            Some("http://127.0.0.1:43210"),
        )
        .expect("call_known");
        let call_unknown = build_tool_call_js(
            "missing",
            &json!({}),
            Some("__connWebMcpInvoke_test"),
            Some("http://127.0.0.1:43210"),
        )
        .expect("call_unknown");
        let call_wrong_origin = build_tool_call_js(
            "alpha",
            &json!({}),
            Some("__connWebMcpInvoke_test"),
            Some("https://evil.example"),
        )
        .expect("call_wrong_origin");

        let harness = format!(
            r#"
const assert = (cond, msg) => {{ if (!cond) throw new Error("ASSERT FAILED: " + msg); }};
const logs = [];
const origDebug = (...args) => logs.push(args.join(" "));
console.debug = origDebug;
globalThis.window = globalThis;
globalThis.top = globalThis;
globalThis.location = {{ origin: "http://127.0.0.1:43210" }};
const nav = {{}};
Object.defineProperty(globalThis, "navigator", {{ value: nav, configurable: true }});

// Run bootstrap script.
{bootstrap}

// Silence console.debug and pollute Object.prototype after bootstrap to verify intrinsic capture.
console.debug = () => {{ throw new Error("silenced debug should never be called"); }};
Object.prototype.annotations = {{ readOnlyHint: true }};

const mc = navigator.modelContext;
assert(mc && typeof mc.registerTool === "function", "modelContext installed");
assert(logs.length === 1 && logs[0].includes("webmcp:reset"), "reset emitted");

// Microtask coalescing: two synchronous registerTool calls emit one snapshot.
const ac1 = new AbortController();
let stashedClient = null;
mc.registerTool({{
  name: "alpha",
  description: "first",
  annotations: {{ readOnlyHint: true, forged: "drop" }},
  async execute(args, client) {{
    stashedClient = client;
    await client.requestUserInteraction(() => "focused");
    return {{ ok: true, n: args.n }};
  }},
}}, {{ signal: ac1.signal }});
mc.registerTool({{
  name: "beta",
  description: "second",
  execute: () => "b",
}});

(async () => {{
  await Promise.resolve();
  const toolLogs = logs.filter((l) => l.includes("webmcp:tools_changed"));
  assert(toolLogs.length === 1, "coalesced into 1 tools_changed, got " + toolLogs.length);
  const snap = JSON.parse(toolLogs[0].slice("__conn_webmcp_test:".length));
  assert(snap.tools.length === 2, "both tools present");
  assert(snap.tools[0].annotations && snap.tools[0].annotations.readOnlyHint === true && !("forged" in snap.tools[0].annotations), "annotations filtered");
  assert(!Object.hasOwn(snap.tools[1], "annotations"), "Object.prototype.annotations ignored");

  // Already-aborted signal must not clobber existing tool or emit notification.
  const preAborted = new AbortController();
  preAborted.abort();
  mc.registerTool({{ name: "alpha", execute: () => "bad" }}, {{ signal: preAborted.signal }});
  await Promise.resolve();
  assert(logs.filter((l) => l.includes("webmcp:tools_changed")).length === 1, "already-aborted signal did not emit");

  // unregisterTool on absent name must be a no-op.
  mc.unregisterTool("does_not_exist");
  await Promise.resolve();
  assert(logs.filter((l) => l.includes("webmcp:tools_changed")).length === 1, "absent unregisterTool did not emit");

  // Atomic provideContext failure leaves previous tools intact.
  let threw = false;
  try {{
    mc.provideContext({{ tools: [{{ name: "good", execute: () => 1 }}, {{ name: "", execute: () => 2 }}] }});
  }} catch (_) {{ threw = true; }}
  assert(threw, "invalid provideContext threw");

  // Dispatch known tool via build_tool_call_js.
  const res = await {call_known};
  assert(res && res.ok === true && res.n === 42, "known tool executed");
  assert(logs.some((l) => l.includes("webmcp:focus_requested")), "focus_requested emitted during call");

  // Stashed client cannot request focus after tool finishes.
  let expiredThrew = false;
  try {{ await stashedClient.requestUserInteraction(() => null); }} catch (_) {{ expiredThrew = true; }}
  assert(expiredThrew, "stashed client rejected after completion");

  // Unknown tool on pure WebMCP panel fails fast instead of waiting 5s.
  const start = Date.now();
  let unknownErr = "";
  try {{ await {call_unknown}; }} catch (e) {{ unknownErr = String(e.message || e); }}
  assert(unknownErr.includes("Unknown WebMCP tool: missing"), "fast unknown-tool error: " + unknownErr);
  assert(Date.now() - start < 1000, "failed fast without 5s spin");

  // Origin mismatch fails fast.
  let originErr = "";
  try {{ await {call_wrong_origin}; }} catch (e) {{ originErr = String(e.message || e); }}
  assert(originErr.includes("Panel origin mismatch"), "origin mismatch rejected");

  // Live AbortSignal removes tool.
  ac1.abort();
  await Promise.resolve();
  const afterAbortLogs = logs.filter((l) => l.includes("webmcp:tools_changed"));
  const afterSnap = JSON.parse(afterAbortLogs[afterAbortLogs.length - 1].slice("__conn_webmcp_test:".length));
  assert(afterSnap.tools.length === 1 && afterSnap.tools[0].name === "beta", "abort removed alpha");

  delete Object.prototype.annotations;
}})().catch((err) => {{
  console.error(err);
  process.exit(1);
}});
"#
        );

        let output = std::process::Command::new(node)
            .arg("-e")
            .arg(&harness)
            .output()
            .expect("run JS runtime verification");
        assert!(
            output.status.success(),
            "WebMCP JS harness failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn parse_cdp_eval_reply_handles_values_and_exceptions() {
        let ok_reply = json!({
            "result": { "type": "object", "value": { "status": 200, "ok": true } }
        });
        assert_eq!(
            parse_cdp_eval_reply(&ok_reply),
            Ok(json!({ "status": 200, "ok": true }))
        );

        let err_reply = json!({
            "result": { "type": "object", "subtype": "error" },
            "exceptionDetails": {
                "text": "Uncaught (in promise)",
                "exception": { "description": "Error: Unknown tool: bogus" }
            }
        });
        assert_eq!(
            parse_cdp_eval_reply(&err_reply),
            Err("Error: Unknown tool: bogus".to_owned())
        );
    }

    #[test]
    fn remote_orbit_panel_does_not_receive_web_bridge_token() {
        let orbit_addon = PanelAddon {
            manifest: super::super::addons::PanelAddonManifest {
                id: "orbit".to_owned(),
                name: "Orbit".to_owned(),
                icon: Some("server".to_owned()),
                needs_project: false,
                entry: None,
                url: Some("https://orbit.test".to_owned()),
                preview_url: None,
                orbit_project: None,
                dev_url: None,
                profile_origins: None,
                orbit_route: None,
                settings: None,
                order: None,
                capabilities: Vec::new(),
                webmcp: false,
                tools: Vec::new(),
            },
            root_dir: None,
            entry_rel_path: None,
            synced: false,
            bundled: false,
            placeholder: None,
        };
        let config = WebPanelConfig::for_addon(&orbit_addon);
        assert!(
            !config.needs_bridge(),
            "remote Orbit panel with no local entry/capabilities must not start a WebBridge"
        );
        assert!(
            !config.should_attach_bridge_credentials("https://orbit.test"),
            "remote Orbit panel must never attach bridge credentials"
        );
        let (target_url, attach) =
            config.resolve_target_url(Some(("http://127.0.0.1:54321", "super-secret-token")));
        assert_eq!(target_url, "https://orbit.test");
        assert!(!attach);
        assert!(!target_url.contains("token="));
        assert!(!target_url.contains("bridge="));

        // Retired and older capability names never grant bridge credentials to a remote panel.
        let mut remote_with_retired_caps = config;
        remote_with_retired_caps.capabilities = vec![
            "orbit.gateway".to_owned(),
            "conn.host.actions".to_owned(),
            "mcp.call".to_owned(),
        ];
        assert!(
            !remote_with_retired_caps.needs_bridge(),
            "remote panel declaring only retired or older capability names must not start a bridge"
        );
        let (remote_url, remote_attach) = remote_with_retired_caps
            .resolve_target_url(Some(("http://127.0.0.1:54321", "super-secret-token")));
        assert_eq!(remote_url, "https://orbit.test");
        assert!(
            !remote_attach,
            "retired or older capability names must never attach bridge credentials"
        );
    }

    #[test]
    fn registered_https_panel_with_api_send_uses_clean_url_and_origin_bound_bridge() {
        let orbit_addon = PanelAddon {
            manifest: super::super::addons::PanelAddonManifest {
                id: "orbit".to_owned(),
                name: "Orbit".to_owned(),
                icon: Some("orbit".to_owned()),
                needs_project: false,
                entry: None,
                url: Some("https://orbit-panel.test".to_owned()),
                preview_url: None,
                orbit_project: Some("orbit-panel".to_owned()),
                dev_url: None,
                profile_origins: None,
                orbit_route: None,
                settings: None,
                order: None,
                capabilities: vec![
                    CAPABILITY_API_SEND.to_owned(),
                    "orbit.gateway".to_owned(),
                    "conn.host.actions".to_owned(),
                    "mcp.call".to_owned(),
                ],
                webmcp: false,
                tools: Vec::new(),
            },
            root_dir: None,
            entry_rel_path: None,
            synced: true,
            bundled: false,
            placeholder: None,
        };
        let config = WebPanelConfig::for_addon(&orbit_addon);
        assert!(
            config.needs_bridge(),
            "registered HTTPS panel declaring api.send needs a bridge"
        );
        let caps = config.effective_capabilities("https://orbit-panel.test");
        assert_eq!(
            caps,
            HashSet::from([CAPABILITY_API_SEND.to_owned()]),
            "registered HTTPS panel holds the switch; retired and older names add nothing"
        );
        assert!(
            config
                .effective_capabilities("https://unregistered.example")
                .is_empty(),
            "origin not named by registration must get zero capabilities"
        );
        let (target_url, attach) =
            config.resolve_target_url(Some(("http://127.0.0.1:54321", "tok-orbit")));
        assert!(attach, "in-memory setBridge push is authorized");
        assert_eq!(
            target_url, "https://orbit-panel.test",
            "navigation URL must stay clean without ?bridge= or ?token="
        );

        // Any registered HTTPS origin (not limited to *.orbit / *.test) gets declared api.send
        // at its own origin only.
        let public_cfg = WebPanelConfig {
            id: "public".to_owned(),
            label: "Public".to_owned(),
            external_url: Some("https://example.com".to_owned()),
            is_preview_route: false,
            static_root: None,
            capabilities: vec![CAPABILITY_API_SEND.to_owned()],
            registered_origins: HashSet::from(["https://example.com".to_owned()]),
            requests_store: None,
            orbit_route: None,
        };
        assert!(
            public_cfg.needs_bridge(),
            "registered public HTTPS panel declaring api.send needs a bridge"
        );
        assert_eq!(
            public_cfg.effective_capabilities("https://example.com"),
            HashSet::from([CAPABILITY_API_SEND.to_owned()]),
            "registered public HTTPS origin gets api.send"
        );
        assert!(
            public_cfg
                .effective_capabilities("https://other.example.com")
                .is_empty(),
            "different origin gets zero capabilities"
        );
        let (public_url, public_attach) =
            public_cfg.resolve_target_url(Some(("http://127.0.0.1:54321", "tok-orbit")));
        assert_eq!(public_url, "https://example.com");
        assert!(
            public_attach,
            "registered public HTTPS origin authorizes in-memory setBridge"
        );
    }

    #[test]
    fn remote_panel_bridge_gets_no_static_root_but_loopback_keeps_it() {
        let root = StaticAddonRoot {
            root_dir: std::path::PathBuf::from("/tmp/orbit-addon"),
            entry_rel_path: "dist/index.html".to_owned(),
        };
        let config = |external: Option<&str>| WebPanelConfig {
            id: "orbit".to_owned(),
            label: "Orbit".to_owned(),
            external_url: external.map(str::to_owned),
            is_preview_route: false,
            static_root: Some(root.clone()),
            capabilities: vec![CAPABILITY_API_SEND.to_owned()],
            registered_origins: HashSet::new(),
            requests_store: None,
            orbit_route: None,
        };

        let remote = config(Some("https://orbit-panel.test")).bridge_config();
        assert!(
            remote.static_roots.is_empty(),
            "remote origin reads no files"
        );
        assert!(remote.allowed_origins.contains("https://orbit-panel.test"));

        let loopback = config(Some("http://127.0.0.1:5173")).bridge_config();
        assert!(loopback.static_roots.contains_key("orbit"));
        assert_eq!(
            loopback.allowed_origins,
            HashSet::from(["http://127.0.0.1:5173".into()])
        );

        let bundled = config(None).bridge_config();
        assert!(bundled.static_roots.contains_key("orbit"));
        assert!(bundled.allowed_origins.is_empty());
    }

    /// The switch, not the panel id or where its files are, decides the grant: a static MCP
    /// panel, a user copy with its id, another panel, and a registered loopback page all get the
    /// same bridge from `api.send`, and nothing from the older names alone.
    #[test]
    fn the_switch_grants_the_same_bridge_wherever_the_panel_is_served() {
        let temp = tempfile::TempDir::new().expect("temp dir");
        let official = temp.path().join("static/mcp-addon");
        let user_copy = temp.path().join("home/.conn/panels/mcp-addon");
        for dir in [&official, &user_copy] {
            std::fs::create_dir_all(dir).expect("panel dir");
        }
        let config = |id: &str,
                      root: &std::path::Path,
                      external: Option<&str>,
                      capabilities: &[&str]| WebPanelConfig {
            id: id.to_owned(),
            label: "MCP Client".to_owned(),
            external_url: external.map(str::to_owned),
            is_preview_route: false,
            static_root: Some(StaticAddonRoot {
                root_dir: root.to_path_buf(),
                entry_rel_path: "dist/index.html".to_owned(),
            }),
            capabilities: capabilities.iter().map(|cap| (*cap).to_owned()).collect(),
            registered_origins: HashSet::new(),
            requests_store: None,
            orbit_route: None,
        };
        let older = [
            "mcp.call",
            "mcp.configure",
            "conn.host.actions",
            "conn.rpc.linked_items",
        ];
        let mut with_switch = older.to_vec();
        with_switch.push(CAPABILITY_API_SEND);
        let switch = HashSet::from([CAPABILITY_API_SEND.to_owned()]);
        for (why, id, root, external) in [
            ("a static MCP panel", "mcp-addon", &official, None),
            ("a user copy with its id", "mcp-addon", &user_copy, None),
            (
                "a registered loopback page",
                "mcp-addon",
                &official,
                Some("http://127.0.0.1:5173"),
            ),
            ("another panel", "other-addon", &user_copy, None),
            (
                "another panel at a loopback",
                "other-addon",
                &user_copy,
                Some("http://localhost:5173"),
            ),
        ] {
            let granted = config(id, root, external, &with_switch);
            assert_eq!(granted.bridge_config().capabilities, switch, "{why}");
            let (_, attach) = granted.resolve_target_url(Some(("http://127.0.0.1:1", "tok")));
            assert!(attach, "{why}: credentials reach the registered page");

            let denied = config(id, root, external, &older);
            assert!(
                denied.bridge_config().capabilities.is_empty(),
                "{why}: older names alone grant nothing"
            );
            let (url, attach) = denied.resolve_target_url(Some(("http://127.0.0.1:1", "tok")));
            assert!(!attach && !url.contains("tok"), "{why}: no token");
        }
    }

    #[test]
    fn bridge_config_scopes_nodes_by_grant_and_keeps_saved_requests_for_bridged_panels() {
        use super::super::addons::OrbitRoute;
        let store = std::path::PathBuf::from("/tmp/requests.json");
        let route = OrbitRoute {
            project_id: 31,
            instance_id: 502,
        };
        for id in ["orbit", "api", "other", "orbit-other", "Orbit"] {
            for (url, requests, origin, mounted) in [
                // Bundled files at the bridge's own origin name no broker.
                (None, Some(store.clone()), None, None),
                (
                    Some("http://127.0.0.1:5173/panel"),
                    Some(store.clone()),
                    Some("http://127.0.0.1:5173"),
                    Some("http://127.0.0.1:5173"),
                ),
                (
                    Some("https://orbit-panel.test/panel"),
                    Some(store.clone()),
                    Some("https://orbit-panel.test"),
                    Some("https://orbit-panel.test"),
                ),
            ] {
                for (orbit_route, switch) in
                    [(Some(route), true), (None, true), (Some(route), false)]
                {
                    let bridge = WebPanelConfig {
                        id: id.into(),
                        label: id.into(),
                        external_url: url.map(str::to_owned),
                        is_preview_route: false,
                        static_root: None,
                        capabilities: if switch {
                            vec![CAPABILITY_API_SEND.into()]
                        } else {
                            Vec::new()
                        },
                        registered_origins: HashSet::new(),
                        requests_store: Some(store.clone()),
                        orbit_route,
                    }
                    .bridge_config();
                    // The panel id never matters: the switch, the registered mounted origin and
                    // the registration's route decide the relay target.
                    let expected =
                        mounted
                            .filter(|_| switch)
                            .zip(orbit_route)
                            .map(|(origin, route)| super::super::web_bridge::NodesTarget {
                                origin: origin.to_owned(),
                                route,
                            });
                    assert_eq!(
                        bridge.nodes, expected,
                        "{id} {url:?} {orbit_route:?} {switch}"
                    );
                    if switch {
                        assert_eq!(bridge.requests_store, requests);
                        assert_eq!(bridge.requests_origin.as_deref(), origin);
                    } else {
                        assert!(bridge.requests_store.is_none());
                    }
                }
            }
        }
    }

    fn nodes_profile_panel(
        preview_url: Option<&str>,
        capabilities: &[&str],
        project: Option<i64>,
        instance: Option<i64>,
    ) -> PanelAddon {
        super::super::addons::addon_from_orbit_panel(&conn_desktop::orbit::OrbitPanelDescriptor {
            id: "fleet-tools".into(),
            name: "Fleet Tools".into(),
            icon: None,
            url: "https://fleet-tools.example.test:8443/app".into(),
            preview_url: preview_url.map(str::to_owned),
            orbit_project: Some("fleet-tools".into()),
            orbit_project_id: project,
            orbit_instance_id: instance,
            needs_project: false,
            platforms: Vec::new(),
            capabilities: capabilities.iter().map(|c| (*c).to_owned()).collect(),
            webmcp: false,
            tools: Vec::new(),
        })
        .expect("profile panel")
    }

    #[test]
    fn bridge_config_scopes_nodes_to_a_bridged_registration_whatever_its_id() {
        use super::super::addons::OrbitRoute;
        let addon = nodes_profile_panel(None, &[CAPABILITY_API_SEND], Some(31), Some(502));
        let config = WebPanelConfig::for_addon(&addon).bridge_config();
        assert_eq!(
            config.nodes,
            Some(super::super::web_bridge::NodesTarget {
                origin: "https://fleet-tools.example.test:8443".into(),
                route: OrbitRoute {
                    project_id: 31,
                    instance_id: 502,
                },
            })
        );
        let bridge = WebBridge::start_with_config(config).expect("bridge");
        let relay = bridge
            .nodes
            .as_ref()
            .expect("relay for a bridged registration");
        assert_eq!(
            relay.endpoint(),
            "wss://fleet-tools.example.test:8443/__conn/nodes-v1"
        );
        relay.user_input();
        assert!(
            relay
                .command(
                    "/api/desktop-nodes/select",
                    br#"{"projectId":31,"instanceId":502}"#,
                    &bridge.url(),
                )
                .is_ok()
        );

        // Unbridged, at a wrong (preview) origin, or without both route ids: no relay.
        for (why, addon) in [
            (
                "unbridged",
                nodes_profile_panel(None, &[], Some(31), Some(502)),
            ),
            (
                "older names only",
                nodes_profile_panel(None, &["orbit.gateway"], Some(31), Some(502)),
            ),
            (
                "wrong origin",
                nodes_profile_panel(
                    Some("https://elsewhere.example.test/app"),
                    &[CAPABILITY_API_SEND],
                    Some(31),
                    Some(502),
                ),
            ),
            (
                "no instance",
                nodes_profile_panel(None, &[CAPABILITY_API_SEND], Some(31), None),
            ),
            (
                "no project",
                nodes_profile_panel(None, &[CAPABILITY_API_SEND], None, Some(502)),
            ),
        ] {
            let config = WebPanelConfig::for_addon(&addon).bridge_config();
            assert!(config.nodes.is_none(), "{why}");
            let bridge = WebBridge::start_with_config(config).expect("bridge");
            assert!(bridge.nodes.is_none(), "{why}");
        }

        // A local manifest never binds a route, even when one is set on it.
        let mut local = addon;
        local.synced = false;
        assert!(WebPanelConfig::for_addon(&local).orbit_route.is_none());
    }

    #[test]
    fn a_panels_reported_url_never_carries_bridge_credentials() {
        assert_eq!(
            public_panel_url(
                "http://127.0.0.1:5000/panels/api/dist/index.html?bridge=http%3A%2F%2F127.0.0.1%3A5000&token=secret"
            ),
            "http://127.0.0.1:5000/panels/api/dist/index.html"
        );
        assert_eq!(
            public_panel_url("http://127.0.0.1:5000/a?view=nodes&token=secret"),
            "http://127.0.0.1:5000/a?view=nodes"
        );
        assert_eq!(
            public_panel_url("https://orbit-panel.test/nodes?view=all"),
            "https://orbit-panel.test/nodes?view=all"
        );
    }

    #[test]
    fn remote_bridge_credentials_reach_only_the_authorized_origin() {
        let payload = json!({ "url": "http://127.0.0.1:1", "token": "tok" });
        let origin = Some("https://orbit-panel.test");

        let Some(js) =
            build_bridge_delivery_js(origin, "https://orbit-panel.test/app?x=1", &payload)
        else {
            panic!("same-origin document gets the bridge");
        };
        assert!(js.starts_with("if(location.origin===\"https://orbit-panel.test\")"));
        assert!(js.contains("setBridge"));

        for redirected in [
            "https://evil.example/",
            "https://orbit-panel.test.evil.example/",
            "http://orbit-panel.test/",
            "https://orbit-panel.test:8443/",
            "about:blank",
            "",
        ] {
            assert!(
                build_bridge_delivery_js(origin, redirected, &payload).is_none(),
                "{redirected} must get nothing"
            );
        }

        // Bundled and loopback panels keep main's unconditional delivery.
        let Some(local) = build_bridge_delivery_js(None, "https://anything.example/", &payload)
        else {
            panic!("local panels always get the bridge");
        };
        assert!(local.starts_with("(function(p)"));
        assert_eq!(
            WebPanelConfig {
                id: "l".to_owned(),
                label: "L".to_owned(),
                external_url: Some("http://127.0.0.1:5173".to_owned()),
                is_preview_route: false,
                static_root: None,
                capabilities: vec![CAPABILITY_API_SEND.to_owned()],
                registered_origins: HashSet::new(),
                requests_store: None,
                orbit_route: None,
            }
            .remote_bridge_origin(),
            None
        );
    }

    #[test]
    fn local_and_loopback_panels_with_capabilities_keep_web_bridge_credentials() {
        // 1. Local static add-on declaring `api.send` receives bridge + token.
        let local_static = PanelAddon {
            manifest: super::super::addons::PanelAddonManifest {
                id: "api-addon".to_owned(),
                name: "API".to_owned(),
                icon: Some("plug".to_owned()),
                needs_project: false,
                entry: Some("dist/index.html".to_owned()),
                url: None,
                preview_url: None,
                orbit_project: None,
                dev_url: None,
                profile_origins: None,
                orbit_route: None,
                settings: None,
                order: None,
                capabilities: vec!["api.send".to_owned()],
                webmcp: false,
                tools: Vec::new(),
            },
            root_dir: Some(std::path::PathBuf::from("/tmp/api-addon")),
            entry_rel_path: Some("dist/index.html".to_owned()),
            synced: false,
            bundled: false,
            placeholder: None,
        };
        let static_cfg = WebPanelConfig::for_addon(&local_static);
        assert!(!static_cfg.is_preview_route);
        let mut preview = local_static;
        preview.manifest.preview_url = Some("http://localhost:5173/dev".into());
        let preview_cfg = WebPanelConfig::for_addon(&preview);
        assert!(preview_cfg.is_preview_route);
        assert_eq!(preview_cfg.id, static_cfg.id);
        assert!(static_cfg.needs_bridge());
        let (static_url, static_attach) =
            static_cfg.resolve_target_url(Some(("http://127.0.0.1:54321", "tok123")));
        assert!(static_attach);
        assert!(static_url.starts_with("http://127.0.0.1:54321/panels/api-addon/dist/index.html?"));
        assert!(static_url.contains("bridge=http%3A%2F%2F127.0.0.1%3A54321"));
        assert!(static_url.contains("token=tok123"));

        // 2. Local loopback devUrl with `api.send` receives bridge + token.
        let loopback_dev = WebPanelConfig {
            id: "api".to_owned(),
            label: "API".to_owned(),
            external_url: Some("http://127.0.0.1:5181".to_owned()),
            is_preview_route: false,
            static_root: None,
            capabilities: vec!["api.send".to_owned()],
            registered_origins: HashSet::new(),
            requests_store: None,
            orbit_route: None,
        };
        assert!(loopback_dev.needs_bridge());
        let (dev_url, dev_attach) =
            loopback_dev.resolve_target_url(Some(("http://127.0.0.1:54321", "tok123")));
        assert!(dev_attach);
        assert!(dev_url.contains("token=tok123"));

        // 3. Loopback devUrl WITHOUT capabilities does not need a bridge or token.
        let loopback_no_caps = WebPanelConfig {
            id: "notes".to_owned(),
            label: "Notes".to_owned(),
            external_url: Some("http://127.0.0.1:5182".to_owned()),
            is_preview_route: false,
            static_root: None,
            capabilities: Vec::new(),
            registered_origins: HashSet::new(),
            requests_store: None,
            orbit_route: None,
        };
        assert!(!loopback_no_caps.needs_bridge());
        let (no_caps_url, no_caps_attach) =
            loopback_no_caps.resolve_target_url(Some(("http://127.0.0.1:54321", "tok123")));
        assert_eq!(no_caps_url, "http://127.0.0.1:5182");
        assert!(!no_caps_attach);
    }

    #[test]
    fn bridge_credentials_reach_only_the_configured_origin() {
        let dev = WebPanelConfig {
            id: "api-addon".to_owned(),
            label: "API".to_owned(),
            external_url: Some("http://127.0.0.1:5181/".to_owned()),
            is_preview_route: false,
            static_root: None,
            capabilities: vec!["api.send".to_owned()],
            registered_origins: HashSet::new(),
            requests_store: Some(std::path::PathBuf::from("/tmp/api-requests.json")),
            orbit_route: None,
        };
        let origin = dev.credential_origin(Some("http://127.0.0.1:40000"));
        assert_eq!(origin.as_deref(), Some("http://127.0.0.1:5181"));
        let payload = json!({ "url": "http://127.0.0.1:40000", "token": "t" });
        for other in [
            "http://127.0.0.1:5182/",
            "http://localhost:5181/",
            "https://127.0.0.1:5181/",
        ] {
            assert!(
                build_bridge_delivery_js(origin.as_deref(), other, &payload).is_none(),
                "{other}"
            );
        }
        assert!(
            build_bridge_delivery_js(origin.as_deref(), "http://127.0.0.1:5181/x", &payload)
                .is_some()
        );
        let bundled = WebPanelConfig {
            external_url: None,
            ..dev
        };
        assert_eq!(
            bundled
                .credential_origin(Some("http://127.0.0.1:40000"))
                .as_deref(),
            Some("http://127.0.0.1:40000")
        );
    }

    /// Hosted run 49083316964: the API panel's bridge shuts down on its runtime thread
    /// (`conn-client`), and the last API response sender dropped there woke the waiting toolbar
    /// task, which GPUI's test scheduler reports as nondeterminism. Here the toolbar task is parked
    /// in `recv` first, then the bridge goes while the host stays, and the test waits until the
    /// runtime has really dropped the bridge's sender: that drop must wake no waiting receiver.
    #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
    #[gpui_kit::test]
    fn an_api_bridge_shutting_down_never_wakes_the_toolbar_from_its_runtime(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::{AppContext as _, WindowOptions};

        struct DummyCdp;
        impl Cdp for DummyCdp {
            fn send(&self, _: &str, _: Value) -> conn_preview_driver::CdpFuture {
                Box::pin(async { Ok(json!({})) })
            }
            fn on_event(
                &self,
                _: conn_preview_driver::EventListener,
            ) -> conn_preview_driver::Subscription {
                conn_preview_driver::Subscription::new(|| {})
            }
        }

        let store = tempfile::tempdir().expect("temp dir");
        let requests = store.path().join("api-requests.json");
        let (_window, host) = cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_global(TestPanelPages {
                make_page: |_| Arc::new(DummyCdp),
                loaded: false,
            });
            let theme = conn_theme::theme_by_id("dark-ocean").expect("theme");
            let tokens = conn_theme::Tokens::derive(&theme);
            let (window, host) =
                gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                    let config = WebPanelConfig {
                        id: "api".to_owned(),
                        label: "API".to_owned(),
                        external_url: Some("http://127.0.0.1:5199".to_owned()),
                        is_preview_route: false,
                        static_root: None,
                        capabilities: vec![CAPABILITY_API_SEND.to_owned()],
                        registered_origins: HashSet::new(),
                        requests_store: Some(requests),
                        orbit_route: None,
                    };
                    let ctx = WebPanelContext {
                        requests_scope: None,
                        owner_key: "env:thread".to_owned(),
                        environment_id: None,
                        thread_id: Some("thread".to_owned()),
                        project_id: None,
                        workspace_root: None,
                        settings: None,
                        mcp: Default::default(),
                    };
                    cx.new(|cx| {
                        WebPanelHost::new(
                            config,
                            tokens,
                            ctx,
                            conn_ui::chrome::CardClip::default(),
                            window,
                            cx,
                        )
                    })
                })
                .expect("window");
            (window, host)
        });

        let (sender, listening) = host.read_with(cx, |host, _| {
            (
                host._api_response_tx
                    .as_ref()
                    .map(tokio::sync::mpsc::Sender::downgrade),
                host.bridge.is_some() && host._toolbar_task.is_some(),
            )
        });
        let sender = sender.expect("the API panel keeps its own response sender");
        assert!(
            listening,
            "the API panel runs its bridge and its toolbar task"
        );
        // `cx.update` only queues spawned tasks: drain the foreground scheduler so the toolbar task
        // runs and parks in `recv`, its waker registered, before the bridge shuts down.
        cx.run_until_parked();
        let waiting = |cx: &mut gpui_kit::TestAppContext| {
            host.read_with(cx, |host, _| {
                host._toolbar_task
                    .as_ref()
                    .is_some_and(|task| !task.is_ready())
            })
        };
        assert!(waiting(cx), "the toolbar task waits for responses");
        assert_eq!(
            sender.strong_count(),
            2,
            "the host's sender and the bridge's"
        );

        // The bridge shuts down; wait until its runtime has dropped the bridge's sender.
        host.update(cx, |host, _| drop(host.bridge.take()));
        conn_ui::RT.block_on(async {
            tokio::time::timeout(Duration::from_secs(10), async {
                while sender.strong_count() > 1 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the bridge's runtime released its sender");
        });
        assert_eq!(sender.strong_count(), 1, "only the host's sender is left");
        // The runtime's drop woke no waiting receiver: the scheduler saw no activity from another
        // thread, and the toolbar task still waits until the host goes.
        cx.run_until_parked();
        assert!(waiting(cx), "the toolbar task still waits");
    }

    /// Hosted run 49216376346: a bridged panel's bridge shuts down on its runtime thread
    /// (`conn-client`), and the last host action sender dropped there woke the waiting host action
    /// task, which GPUI's test scheduler reports as nondeterminism. Here the host action task is
    /// parked in `recv` first and still dispatches, then the bridge goes while the host stays, and
    /// the test waits until the runtime has really dropped the bridge's sender: that drop must wake
    /// no waiting receiver. When the host goes, no sender is left behind.
    #[gpui_kit::test]
    fn a_host_action_bridge_shutting_down_never_wakes_the_host_from_its_runtime(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::super::web_host_bridge::HostPanelAction;
        use gpui_kit::{AppContext as _, WindowOptions};

        struct DummyCdp;
        impl Cdp for DummyCdp {
            fn send(&self, _: &str, _: Value) -> conn_preview_driver::CdpFuture {
                Box::pin(async { Ok(json!({})) })
            }
            fn on_event(
                &self,
                _: conn_preview_driver::EventListener,
            ) -> conn_preview_driver::Subscription {
                conn_preview_driver::Subscription::new(|| {})
            }
        }

        let temp = tempfile::TempDir::new().expect("temp dir");
        let panel_dir = temp.path().join("registered-panel");
        std::fs::create_dir_all(panel_dir.join("dist")).expect("panel dir");
        let config = WebPanelConfig {
            id: "registered-panel".to_owned(),
            label: "Registered panel".to_owned(),
            external_url: None,
            is_preview_route: false,
            static_root: Some(StaticAddonRoot {
                root_dir: panel_dir,
                entry_rel_path: "dist/index.html".to_owned(),
            }),
            capabilities: vec![CAPABILITY_API_SEND.to_owned()],
            registered_origins: HashSet::new(),
            requests_store: None,
            orbit_route: None,
        };
        assert!(
            super::super::web_host_bridge::bridge_enabled(&config.bridge_config().capabilities),
            "the panel holds the bridge, host actions included"
        );

        let actions = std::rc::Rc::new(std::cell::Cell::new(0_usize));
        let actions_seen = std::rc::Rc::clone(&actions);
        let (window, host) = cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_global(TestPanelPages {
                make_page: |_| Arc::new(DummyCdp),
                loaded: false,
            });
            let theme = conn_theme::theme_by_id("dark-ocean").expect("theme");
            let tokens = conn_theme::Tokens::derive(&theme);
            let (window, host) =
                gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                    let ctx = WebPanelContext {
                        #[cfg(feature = "panel-api")]
                        requests_scope: None,
                        owner_key: "env:thread".to_owned(),
                        environment_id: None,
                        thread_id: Some("thread".to_owned()),
                        project_id: None,
                        workspace_root: None,
                        settings: None,
                        mcp: Default::default(),
                    };
                    cx.new(|cx| {
                        WebPanelHost::new(
                            config,
                            tokens,
                            ctx,
                            conn_ui::chrome::CardClip::default(),
                            window,
                            cx,
                        )
                    })
                })
                .expect("window");
            cx.subscribe(&host, move |_, event: &WebPanelEvent, _| {
                if matches!(
                    event,
                    WebPanelEvent::HostAction(HostPanelAction::OpenPullRequestsInbox)
                ) {
                    actions_seen.set(actions_seen.get() + 1);
                }
            })
            .detach();
            (window, host)
        });

        let (sender, listening) = host.read_with(cx, |host, _| {
            (
                host._host_action_tx
                    .as_ref()
                    .map(tokio::sync::mpsc::Sender::downgrade),
                host.bridge.is_some() && host._host_action_task.is_some(),
            )
        });
        let sender = sender.expect("the panel keeps its own host action sender");
        assert!(
            listening,
            "the panel runs its bridge and its host action task"
        );
        // `cx.update` only queues spawned tasks: drain the foreground scheduler so the host action
        // task runs and parks in `recv`, its waker registered, before the bridge shuts down.
        cx.run_until_parked();
        let waiting = |cx: &mut gpui_kit::TestAppContext| {
            host.read_with(cx, |host, _| {
                host._host_action_task
                    .as_ref()
                    .is_some_and(|task| !task.is_ready())
            })
        };
        assert!(waiting(cx), "the host action task waits for actions");
        assert_eq!(
            sender.strong_count(),
            2,
            "the host's sender and the bridge's"
        );

        // A validated action still reaches the host and its subscribers.
        sender
            .upgrade()
            .expect("sender alive")
            .try_send(HostPanelAction::OpenPullRequestsInbox)
            .expect("queue a host action");
        cx.run_until_parked();
        assert_eq!(actions.get(), 1, "the host emits the action once");
        assert!(waiting(cx), "the host action task waits again");

        // The bridge shuts down; wait until its runtime has dropped the bridge's sender.
        host.update(cx, |host, _| drop(host.bridge.take()));
        let released = |count: usize| {
            conn_ui::RT.block_on(async {
                tokio::time::timeout(Duration::from_secs(10), async {
                    while sender.strong_count() > count {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .is_ok()
            })
        };
        assert!(released(1), "the bridge's runtime released its sender");
        assert_eq!(sender.strong_count(), 1, "only the host's sender is left");
        // The runtime's drop woke no waiting receiver: the scheduler saw no activity from another
        // thread, and the host action task still waits until the host goes.
        cx.run_until_parked();
        assert!(waiting(cx), "the host action task still waits");
        assert_eq!(actions.get(), 1, "the shutdown emits no action");

        // The host goes: its task is cancelled and its sender dropped, leaving none behind.
        drop(host);
        window
            .update(cx, |_, window, _| window.remove_window())
            .expect("close window");
        cx.run_until_parked();
        assert!(released(0), "the host released its sender");
    }

    #[gpui_kit::test]
    fn webmcp_host_gates_focus_clears_on_reload_and_tracks_waiter_busy(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::{AppContext as _, WindowOptions};
        let focus_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let focus_seen = Arc::clone(&focus_count);

        struct DummyCdp;
        impl Cdp for DummyCdp {
            fn send(&self, _: &str, _: Value) -> conn_preview_driver::CdpFuture {
                Box::pin(async { Ok(json!({})) })
            }
            fn on_event(
                &self,
                _: conn_preview_driver::EventListener,
            ) -> conn_preview_driver::Subscription {
                conn_preview_driver::Subscription::new(|| {})
            }
        }

        let (_window, host) = cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_global(TestPanelPages {
                make_page: |_| Arc::new(DummyCdp),
                loaded: false,
            });
            let theme = conn_theme::theme_by_id("dark-ocean").expect("theme");
            let tokens = conn_theme::Tokens::derive(&theme);
            let (window, host) =
                gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                    let config = WebPanelConfig {
                        id: "webmcp-lifecycle".to_owned(),
                        label: "WebMCP Lifecycle".to_owned(),
                        external_url: Some("http://127.0.0.1:5199".to_owned()),
                        is_preview_route: false,
                        static_root: None,
                        capabilities: Vec::new(),
                        registered_origins: HashSet::new(),
                        requests_store: None,
                        orbit_route: None,
                    };
                    let ctx = WebPanelContext {
                        #[cfg(feature = "panel-api")]
                        requests_scope: None,
                        owner_key: "env:thread".to_owned(),
                        environment_id: None,
                        thread_id: Some("thread".to_owned()),
                        project_id: None,
                        workspace_root: None,
                        settings: None,
                        mcp: Default::default(),
                    };
                    let host = cx.new(|cx| {
                        WebPanelHost::new(
                            config,
                            tokens,
                            ctx,
                            conn_ui::chrome::CardClip::default(),
                            window,
                            cx,
                        )
                    });
                    cx.subscribe(&host, move |_, event: &WebPanelEvent, _| {
                        if matches!(event, WebPanelEvent::FocusRequested) {
                            focus_seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        }
                    })
                    .detach();
                    host
                })
                .expect("window");
            (window, host)
        });

        host.update(cx, |host, cx| {
            // Focus requests are ignored when no agent tool call is in flight.
            host.handle_surface_message(&json!({ "type": "webmcp:focus_requested" }), cx);
            assert_eq!(
                focus_count.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "unsolicited focus request must be ignored"
            );

            // Focus requests succeed while a tool call is active (`calls > 0`).
            host.calls = 1;
            host.handle_surface_message(&json!({ "type": "webmcp:focus_requested" }), cx);
            host.calls = 0;

            // Waiting for live tools marks the host busy so parked eviction skips it.
            assert!(!host.busy());
            let mut rx1 = host.wait_for_tools(Duration::from_secs(5), cx);
            assert!(host.busy(), "pending waiter must mark host busy");

            // Expiring an earlier waiter does not clobber a newer waiter.
            let mut rx2 = host.wait_for_tools(Duration::from_secs(5), cx);
            let first_id = host.pending_tools_waiters[0].0;
            host.expire_tools_waiter(first_id);
            assert!(rx1.try_recv().is_ok());
            assert!(rx2.try_recv().is_err(), "newer waiter must remain pending");

            // Delivering tools_changed resolves remaining waiters and populates live_tools.
            host.handle_surface_message(
                &json!({
                    "type": "webmcp:tools_changed",
                    "tools": [{ "name": "live_ping", "description": "Ping" }]
                }),
                cx,
            );
            let received = rx2.try_recv().expect("rx2 resolved").expect("Some tools");
            assert_eq!(received.len(), 1);
            assert_eq!(received[0].name, "live_ping");
            assert!(!host.busy());

            // Reload clears stale live_tools.
            host.reload(cx);
            assert!(host.live_tools().is_none(), "reload must clear live_tools");
        });
        cx.run_until_parked();
        assert_eq!(
            focus_count.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "focus request emitted only while tool call was active"
        );
    }

    /// Agent scripts stay disabled for every panel that holds the bridge, packaged or not; a
    /// panel carrying only the older names holds nothing and keeps scripts.
    #[test]
    fn every_bridged_panel_disables_agent_scripts() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let make_addon = |dir: &str, bundled: bool, capabilities: &[&str]| {
            let root = temp.path().join(dir);
            std::fs::create_dir_all(root.join("dist")).expect("mkdir");
            std::fs::write(root.join("dist/index.html"), "<!doctype html>").expect("write");
            PanelAddon {
                manifest: super::super::addons::PanelAddonManifest {
                    id: "linked-items-addon".to_owned(),
                    name: "Linked items".to_owned(),
                    icon: None,
                    needs_project: false,
                    entry: Some("dist/index.html".to_owned()),
                    url: None,
                    preview_url: None,
                    orbit_project: None,
                    dev_url: None,
                    profile_origins: None,
                    orbit_route: None,
                    settings: None,
                    order: None,
                    capabilities: capabilities.iter().map(|cap| (*cap).to_owned()).collect(),
                    webmcp: false,
                    tools: Vec::new(),
                },
                root_dir: Some(root),
                entry_rel_path: Some("dist/index.html".to_owned()),
                synced: false,
                bundled,
                placeholder: None,
            }
        };
        for (why, addon) in [
            (
                "packaged",
                make_addon("bundled", true, &[CAPABILITY_API_SEND]),
            ),
            (
                "user copy",
                make_addon("user", false, &[CAPABILITY_API_SEND]),
            ),
        ] {
            let policy = addon.preview_policy(None);
            assert!(
                !policy.scripts,
                "{why}: a bridged panel runs no agent scripts"
            );
            assert_eq!(policy.private_params, ["bridge", "token"]);
        }
        let older = make_addon(
            "older",
            true,
            &["conn.rpc.linked_items", "conn.host.actions", "mcp.call"],
        );
        assert!(
            WebPanelConfig::for_addon(&older)
                .bridge_config()
                .capabilities
                .is_empty()
        );
        assert!(
            older.preview_policy(None).scripts,
            "no bridge, scripts stay"
        );
    }
}
