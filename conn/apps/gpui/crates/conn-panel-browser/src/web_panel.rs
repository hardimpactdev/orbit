//! Lazy offscreen CEF host for web-based right-panel apps (`apps/gpui/panels/*` and add-ons).
//!
//! Composes [`IsolatedSurface`] to share all offscreen CEF painting, resize/DPI, mouse/scroll,
//! keyboard/clipboard, Annotator DOM hit-testing, and `run_js` machinery without duplicating
//! `BrowserView` wiring. A panel that needs a bridge gets an authenticated loopback bridge session
//! (which also serves offline add-on static assets) from the persistent panel service
//! ([`crate::panel_session`]), so the bridge, its Nodes lease and its MCP servers outlive a
//! Conn restart; the host pushes theme tokens + active thread/project context live via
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
use super::web_bridge::{CAPABILITY_API_SEND, StaticAddonRoot, WebBridgeConfig};
use super::web_host_bridge::{client_outcome, upstream_pump};
use crate::isolated_surface::{IsolatedSurface, SurfaceEvent};
use crate::page_use::PageUse;
use crate::panel_colours::PanelColours;
use crate::preview_host::{BrowserHandle, PageFacts};
use conn_panel_service_proto::{BridgeSessionId, SessionConfig, SessionSnapshot, ShellToService};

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
    /// `static_root` is served via the panel's bridge session.
    pub external_url: Option<String>,
    /// An explicit preview route overrides the panel's canonical source.
    pub is_preview_route: bool,
    /// Optional local static directory served under `/panels/<id>/...` on the bridge.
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
    /// The rest of the registration's identity that decides whether its page can be kept across
    /// a Conn restart.
    pub identity: AddonIdentity,
}

/// What of a registration, beyond its page and bridge, decides whether a mounted host still
/// fits it ([`crate::addons::PanelAddon::same_host`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AddonIdentity {
    /// Loaded from a packaged copy.
    pub bundled: bool,
    /// Loaded from the Orbit profile.
    pub synced: bool,
    /// The placeholder, if the entry is one.
    pub placeholder: Option<String>,
    /// The manifest settings, serialized.
    pub settings: Option<String>,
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
            identity: AddonIdentity {
                bundled: addon.bundled,
                synced: addon.synced,
                placeholder: addon.placeholder.as_ref().map(|p| format!("{p:?}")),
                settings: addon
                    .manifest
                    .settings
                    .as_ref()
                    .and_then(|settings| serde_json::to_string(settings).ok()),
            },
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

    /// True when this panel needs a bridge session (either to serve local static `entry` files
    /// or to expose granted capabilities to a registered origin). Only such a panel starts the
    /// persistent panel service.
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
        }
    }

    /// True when the bridge URL + bearer token may be exposed to `base_url`.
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
    /// The Conn Server environment that owns the panel: the one a host action such as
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
///
/// The page is what the card beside it really shows, and what stands on it keeps the contrast the
/// theme gave it: [`PanelColours`].
#[must_use]
pub fn theme_payload(tokens: &Tokens) -> Value {
    let colours = PanelColours::for_theme(tokens);
    let appearance = match tokens.appearance {
        Appearance::Dark => "dark",
        Appearance::Light => "light",
    };

    // Native tokens that Linked items derives where they are not sent. Unchanged ones are sent as
    // that same formula, so that a page never keeps those of the theme before.
    let (line, highlight) = if colours.derives(tokens) {
        let (line, highlight) = match tokens.appearance {
            Appearance::Dark => ("92.135%", "8%"),
            Appearance::Light => ("93.333%", "6%"),
        };
        (
            format!("color-mix(in oklab, var(--shell-divider) {line}, var(--foreground))"),
            format!("color-mix(in srgb, var(--foreground) {highlight}, transparent)"),
        )
    } else {
        (
            rgba_to_css(colours.shell_divider_header()),
            rgba_to_css(colours.shell_highlight()),
        )
    };

    let mut vars = Map::new();
    let entries: [(&str, String); 32] = [
        ("--background", rgba_to_css(colours.page())),
        ("--foreground", rgba_to_css(colours.foreground())),
        ("--muted", rgba_to_css(colours.muted())),
        (
            "--muted-foreground",
            rgba_to_css(colours.muted_foreground()),
        ),
        ("--card", rgba_to_css(tokens.card)),
        ("--card-foreground", rgba_to_css(tokens.card_foreground)),
        ("--popover", rgba_to_css(colours.popover())),
        (
            "--popover-foreground",
            rgba_to_css(colours.popover_foreground()),
        ),
        ("--secondary", rgba_to_css(tokens.secondary)),
        (
            "--secondary-foreground",
            rgba_to_css(tokens.secondary_foreground),
        ),
        ("--border", rgba_to_css(colours.border())),
        ("--ring", rgba_to_css(colours.ring())),
        ("--primary", rgba_to_css(colours.primary())),
        (
            "--primary-foreground",
            rgba_to_css(colours.primary_foreground()),
        ),
        ("--accent", rgba_to_css(tokens.accent)),
        ("--accent-foreground", rgba_to_css(tokens.accent_foreground)),
        ("--destructive", rgba_to_css(colours.destructive())),
        (
            "--destructive-foreground",
            rgba_to_css(colours.destructive_foreground()),
        ),
        ("--success", rgba_to_css(colours.success())),
        (
            "--success-foreground",
            rgba_to_css(colours.success_foreground()),
        ),
        ("--warning", rgba_to_css(colours.warning())),
        (
            "--warning-foreground",
            rgba_to_css(colours.warning_foreground()),
        ),
        ("--info", rgba_to_css(colours.info())),
        ("--info-foreground", rgba_to_css(colours.info_foreground())),
        ("--code-background", rgba_to_css(tokens.code_background)),
        ("--shell-field", rgba_to_css(tokens.shell_field)),
        ("--shell-control", rgba_to_css(colours.shell_control())),
        ("--shell-divider", rgba_to_css(colours.shell_divider())),
        ("--shell-divider-header", line),
        ("--shell-highlight", highlight),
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

/// The Hub a page sends its requests to, when the environment names one.
#[cfg(not(test))]
pub(crate) fn page_hub_origin() -> Option<String> {
    conn_desktop::orbit::hub::panel_hub_origin_from(|name| std::env::var(name).ok())
}

#[cfg(test)]
thread_local! {
    /// What [`page_hub_origin`] reads in place of the environment.
    static HUB_ENV_FOR_TEST: std::cell::RefCell<HashMap<&'static str, &'static str>> = std::cell::RefCell::default();
}

#[cfg(test)]
pub(crate) fn page_hub_origin() -> Option<String> {
    conn_desktop::orbit::hub::panel_hub_origin_from(|name| {
        HUB_ENV_FOR_TEST.with_borrow(|env| env.get(name).map(|value| (*value).to_owned()))
    })
}

/// What a page receives in `setBridge`. `hubUrl` is there only when the environment names a Hub: a
/// page sends its Hub requests to the default one otherwise.
fn bridge_payload(url: &str, token: &str, hub_url: Option<&str>) -> Value {
    let mut payload = json!({ "url": url, "token": token });
    if let Some(hub_url) = hub_url {
        payload["hubUrl"] = json!(hub_url);
    }
    payload
}

/// A loopback panel's address with the configured Hub beside its bridge credentials, so its first
/// request, sent before `setBridge`, goes there too. Any other address stays as it is.
fn with_hub_param(target_url: String, hub_url: Option<&str>) -> String {
    let (Some(hub_url), true) = (hub_url, super::addons::is_loopback_url(&target_url)) else {
        return target_url;
    };
    let Ok(mut parsed) = url::Url::parse(&target_url) else {
        return target_url;
    };
    parsed.query_pairs_mut().append_pair(HUB_URL_PARAM, hub_url);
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

/// Visibility is optional even after bootstrap. Before then only its latest value matters.
fn build_visibility_js(visible: bool) -> String {
    format!(
        r#"(function(p){{
            if(window.__connPanel){{
                if(typeof window.__connPanel.setVisible==="function") window.__connPanel.setVisible(p);
                return;
            }}
            const pending = window.__connPanelPending ??= [];
            for(let i = pending.length - 1; i >= 0; i--){{
                if(pending[i].type==="visibility") pending.splice(i, 1);
            }}
            pending.push({{type:"visibility",payload:p}});
        }})({visible});"#
    )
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

/// Queues the session's bridge credentials before the page's own module scripts run, strictly for
/// top-level documents at the authorized origin. Eliminates the boot-before-`PageLoaded` race on
/// Service-Worker-cached remote panels without putting bearer tokens into URLs or cache keys.
fn build_document_start_bridge_js(origin: &str, plan: &ViewPlan) -> Option<String> {
    if !plan.attach_bridge_credentials || plan.bridge_origin.as_deref() != Some(origin) {
        return None;
    }
    let url = plan.bridge_url.as_deref()?;
    let token = plan.bridge_token.as_deref()?;
    let payload = bridge_payload(url, token, plan.hub_url.as_deref());
    let call = build_panel_call_js("bridge", "setBridge", &payload)?;
    let origin_json = serde_json::to_string(origin).ok()?;
    Some(format!(
        "if(window===window.top&&location.origin==={origin_json}){{{call}}}"
    ))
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
                if (toolName === undefined) {{\
                    scheduleNotifyTools();\
                    return {{ handled: false, hasTools: mapSize.call(registry) > 0 }};\
                }}\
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
/// Asks a reattached page's WebMCP bootstrap, through its secret invoke key, to report its tool
/// catalog again (the host that recorded it is gone).
fn build_webmcp_reannounce_js(invoke_key: &str) -> String {
    let key = serde_json::to_string(invoke_key).unwrap_or_else(|_| "\"\"".to_owned());
    format!("void (typeof window[{key}] === \"function\" && window[{key}]());")
}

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

/// The query parameters that carry a loopback panel's bridge in its address.
pub const BRIDGE_URL_PARAMS: [&str; 3] = ["bridge", "token", HUB_URL_PARAM];

/// The one of [`BRIDGE_URL_PARAMS`] that names a configured Hub.
const HUB_URL_PARAM: &str = "bridge_hub";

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

/// The folder a panel's address is in: its path up to and including the last slash.
fn panel_folder(target: &url::Url) -> &str {
    let path = target.path();
    &path[..=path.rfind('/').unwrap_or(0)]
}

/// The route of `address` below the panel address `target`, without bridge credentials. `None` off
/// the panel's origin or folder.
fn route_below(target: &str, address: &str) -> Option<String> {
    let target = url::Url::parse(target).ok()?;
    let address = url::Url::parse(&public_panel_url(address)).ok()?;
    if target.origin() != address.origin() {
        return None;
    }
    let below = address.path().strip_prefix(panel_folder(&target))?;
    let query = address.query().filter(|query| !query.is_empty());
    let query = query.map(|query| format!("?{query}")).unwrap_or_default();
    let fragment = address.fragment();
    let fragment = fragment.map(|part| format!("#{part}")).unwrap_or_default();
    Some(format!("/{below}{query}{fragment}"))
}

/// The address of `route` below the panel address `target`, with the bridge credentials `target`
/// carries. It never leaves the panel's origin and folder.
fn address_at(target: &str, route: &str) -> Option<String> {
    let target = url::Url::parse(target).ok()?;
    let folder = panel_folder(&target);
    let mut address = target.join(folder).ok()?;
    address = address
        .join(&format!("./{}", route.strip_prefix('/')?))
        .ok()?;
    if address.origin() != target.origin() || !address.path().starts_with(folder) {
        return None;
    }
    let bridge: Vec<(String, String)> = target
        .query_pairs()
        .filter(|(key, _)| BRIDGE_URL_PARAMS.contains(&key.as_ref()))
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    if !bridge.is_empty() {
        address.query_pairs_mut().extend_pairs(bridge);
    }
    Some(address.into())
}

/// What a web panel tells its owner.
#[derive(Debug)]
pub enum WebPanelEvent {
    CallsFinished,
    /// The panel loaded a page; the preview host reports its address.
    PageChanged,
    /// The main frame's address changed, a same-document `pushState` included.
    AddressChanged,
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
    /// How many times the page's view was replaced (a new session, a lost service).
    #[cfg(any(test, feature = "test-support"))]
    views_for_test: usize,
    _surface_sub: Subscription,
    /// The panel's configuration, kept to rebuild its view for a new session.
    config: WebPanelConfig,
    card_clip: conn_ui::chrome::CardClip,
    /// The device scale the view was last made at.
    scale: f32,
    /// Whether the panel needs a bridge session at all (`WebPanelConfig::needs_bridge`), until
    /// its tab closes.
    wants_session: bool,
    /// The panel's bridge session in the persistent panel service, once it has one.
    session: Option<SessionSnapshot>,
    /// Raised each time the host asks for a new session, so a late answer to an older request
    /// is dropped.
    session_generation: u64,
    /// True while a `PanelSessions::open` request for the current `session_generation` is in flight.
    session_opening: bool,
    /// The session's configuration as the service last recorded it, for a session recovered
    /// from an earlier Conn, until its page was taken over or replaced.
    recovered: Option<SessionConfig>,
    /// The key this panel's sessions are recorded under: its owner and its id.
    owner_panel_key: String,
    /// The transport, for `Drop`.
    transport: Option<Arc<dyn crate::panel_session::ServiceTransport>>,
    /// Stops the pump relaying the upstream streams to the session's `/conn/events`: the
    /// owner's server refreshes and shell updates, and the Orbit Tasks feed. Dropping it ends
    /// the pump cooperatively, so it cancels its server streams on the way out.
    upstream_stop: Option<oneshot::Sender<()>>,
    /// Whether the session's connection ended and the session waits to be attached again. The
    /// session and the page stay; nothing names the session to the service meanwhile.
    session_suspended: bool,
    /// The connection the session is attached on; `None` while suspended.
    session_link: Option<crate::panel_service::ConnectionId>,
    orbit_tasks: Option<Arc<crate::orbit_tasks::OrbitTasksRuntime>>,
    /// The MCP context the session was last given, and whether its editor is on screen.
    mcp_context: Option<conn_panel_service_proto::McpContextConfig>,
    mcp_visible: bool,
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
    /// Whether the address is one the user or an agent chose here ([`Self::own_route`]).
    page_use: PageUse,
    inputs: u64,
    /// The route another Mac moved this tab to, until there is a page to show it.
    route: Option<String>,
    /// The name agents see for this panel's desktop tabs, such as "Orbit (panel)".
    preview_title: String,
    /// The desktop tabs agents drive this panel through: one per thread that holds it.
    preview_handles: Vec<(BrowserTabId, Arc<BrowserHandle>)>,
    /// Whether the page's control went to the handles since the page was made.
    control_attached: bool,
    /// The desktop tab whose thread the shared page shows now. Agents of other threads holding
    /// this panel are refused while it shows someone else's.
    serving: tokio::sync::watch::Sender<Option<BrowserTabId>>,
    /// The console prefix the page's WebMCP bootstrap reports through.
    webmcp_console_prefix: String,
    /// Per-host secret window property name used by CDP `Runtime.evaluate` to dispatch WebMCP
    /// tools stored in the bootstrap script's private closure registry.
    webmcp_invoke_key: String,
    /// Live WebMCP tools reported by this panel via `navigator.modelContext`, when any mutation
    /// has occurred in the active document.
    live_tools: Option<Vec<PanelAddonTool>>,
    /// Waiters awaiting initial WebMCP tool discovery for a cold-booted panel.
    next_tools_waiter_id: u64,
    pending_tools_waiters: Vec<(u64, oneshot::Sender<Option<Vec<PanelAddonTool>>>)>,
    /// Live `Connection` handle the panel's forwarded Conn calls and streams use (for primary or
    /// linked environments).
    connection_tx: tokio::sync::watch::Sender<Option<conn_client::Connection>>,
    /// Docked native debug toolbar for a panel that holds the bridge switch.
    #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
    laravel_toolbar: Option<Entity<WebToolbar>>,
    #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
    toolbar_visible: bool,
    #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
    toolbar_area: Option<Rc<Cell<Option<conn_web::Rect>>>>,
    #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
    _toolbar_subs: Vec<Subscription>,
}

impl EventEmitter<WebPanelEvent> for WebPanelHost {}

impl Drop for WebPanelHost {
    fn drop(&mut self) {
        self.detach_preview();
        self.stop_upstream_pump();
        // A panel that goes without its tab closing (its owner went, the app quit) ends its
        // session, unless this Conn detached for the next one, which reattaches to it.
        // Only on the connection the session is attached on: a suspended session is closed by
        // the hub when the link comes back to the same service, and never on another.
        if let (Some(session), Some(transport), Some(link)) = (
            self.session.take(),
            self.transport.take(),
            self.session_link.take(),
        ) && !transport.detaching()
        {
            let _ = transport.send_on(
                link,
                ShellToService::CloseSession {
                    request_id: conn_panel_service_proto::RequestId(0),
                    session_id: session.session_id,
                },
            );
        }
    }
}

impl fmt::Debug for WebPanelHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebPanelHost")
            .field("panel_id", &self.panel_id)
            .field("session", &self.session.as_ref().map(|s| s.session_id))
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

/// The keys a forwarded request was made under, as the service reports them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ForwardKeys {
    pub upstream_key: Option<String>,
    pub context_key: Option<String>,
}

/// A reattachment under way: what its answer is checked against.
struct Reattach {
    session_id: BridgeSessionId,
    generation: u64,
    connection: crate::panel_service::ConnectionId,
    /// The bridge the page uses: a session answering with another one is not the page's.
    base_url: String,
    /// What was sent, so a change made meanwhile follows.
    sent_config: SessionConfig,
}

impl Reattach {
    /// The panel went before the answer: an attached session is closed where it was attached;
    /// one whose connection ended waits for the next link (which closes it there).
    fn host_gone(
        &self,
        reply: crate::panel_session::Reply,
        host: gpui_kit::WeakEntity<WebPanelHost>,
        cx: &mut gpui_kit::App,
    ) {
        match reply {
            crate::panel_session::Reply::Session(_) => {
                crate::panel_session::PanelSessions::close_on(
                    Some(self.connection),
                    self.session_id,
                    None,
                    cx,
                );
            }
            crate::panel_session::Reply::Error { code: None, .. } => {
                crate::panel_session::PanelSessions::reattach_later(self.session_id, host, cx);
            }
            _ => crate::panel_session::PanelSessions::forget_session(self.session_id, cx),
        }
    }
}

/// What a page's view is made from.
struct ViewPlan {
    target_url: String,
    attach_bridge_credentials: bool,
    bridge_origin: Option<String>,
    bridge_url: Option<String>,
    bridge_token: Option<String>,
    /// The Hub the environment names, for the page's own Hub requests.
    hub_url: Option<String>,
}

impl WebPanelHost {
    /// Mounts the offscreen CEF surface for `config`; a panel that needs a bridge gets its
    /// session from the persistent panel service first.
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

    /// Mounts the panel with its owner's live `Connection` and the app's
    /// [`crate::orbit_tasks::OrbitTasksRuntime`]. A panel that needs a bridge
    /// ([`WebPanelConfig::needs_bridge`]) starts the persistent panel service if none runs, and
    /// shows its page once its session is there; any other panel starts nothing.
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
        let (connection_tx, _) = tokio::sync::watch::channel(connection);
        let wants_session = config.needs_bridge();
        let switch = super::web_host_bridge::bridge_enabled(&config.switch());
        #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
        let (laravel_toolbar, toolbar_visible, toolbar_area, _toolbar_subs) =
            if wants_session && switch {
                let area = Rc::new(Cell::new(None));
                let tab_key = api_toolbar_tab_key(&context);
                let root = context.workspace_root.clone().map(std::path::PathBuf::from);
                let toolbar_clip = card_clip.clone();
                // The API Client only. Its old id `api` resolves to it before it mounts, unless
                // another panel is registered as `api`.
                let docked = config.id == super::addons::API_CLIENT_ADDON_ID;
                let toolbar = cx.new(|cx| {
                    let mut bar = WebToolbar::new(
                        tokens.clone(),
                        Rc::new(RefCell::new(None)),
                        area.clone(),
                        cx,
                    )
                    .with_frame_corners(move |bounds| toolbar_clip.frame_corners(bounds));
                    if docked {
                        bar = bar.docked();
                    }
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
                (
                    Some(toolbar),
                    initial_visible,
                    Some(area),
                    vec![event_sub, observe_sub],
                )
            } else {
                (None, false, None, Vec::new())
            };
        #[cfg(not(all(feature = "panel-api", feature = "panel-web-toolbar")))]
        let _ = switch;
        let panel_id = config.id.clone();
        let label = config.label.clone();
        let preview_title = format!("{label} (panel)");
        let owner_panel_key = format!("{}\u{1f}{}", context.owner_key, config.id);
        let webmcp_console_prefix = format!("__conn_webmcp_{}:", uuid::Uuid::new_v4().simple());
        let webmcp_invoke_key = format!("__connWebMcpInvoke_{}", uuid::Uuid::new_v4().simple());
        let scale = window.scale_factor();
        // A panel without a bridge shows its page now; one with a bridge shows none until its
        // session is there.
        let plan = (!wants_session).then(|| Self::plan_view(&config, None));
        let (surface, surface_sub) = Self::make_surface(
            &config,
            plan.as_ref(),
            &webmcp_console_prefix,
            &webmcp_invoke_key,
            &card_clip,
            &tokens,
            scale,
            cx,
        );
        let plan = plan.unwrap_or(ViewPlan {
            target_url: String::new(),
            attach_bridge_credentials: false,
            bridge_origin: None,
            bridge_url: None,
            bridge_token: None,
            hub_url: None,
        });

        #[cfg(any(test, feature = "test-support"))]
        let test_page = cx
            .try_global::<TestPanelPages>()
            .map(|pages| (pages.make_page)(&context));
        let mut host = Self {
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
            #[cfg(any(test, feature = "test-support"))]
            views_for_test: 1,
            surface,
            _surface_sub: surface_sub,
            config,
            card_clip,
            scale,
            wants_session,
            session: None,
            session_generation: 0,
            session_opening: false,
            recovered: None,
            owner_panel_key,
            transport: None,
            upstream_stop: None,
            session_suspended: false,
            session_link: None,
            orbit_tasks,
            mcp_context: None,
            mcp_visible: false,
            attach_bridge_credentials: plan.attach_bridge_credentials,
            bridge_origin: plan.bridge_origin,
            tokens,
            context,
            #[cfg(not(any(test, feature = "test-support")))]
            page_loaded: false,
            panel_id,
            label,
            load_failure: None,
            retry_focus: cx.focus_handle().tab_index(0).tab_stop(true),
            next_tool_call_id: 1,
            calls: 0,
            last_used: std::time::Instant::now(),
            tab_open: false,
            pending_tool_calls: Vec::new(),
            pending_notices: Vec::new(),
            target_url: plan.target_url,
            address: None,
            page_use: PageUse::default(),
            inputs: 0,
            route: None,
            preview_title,
            preview_handles: Vec::new(),
            control_attached: false,
            serving: tokio::sync::watch::Sender::new(None),
            webmcp_console_prefix,
            webmcp_invoke_key,
            live_tools: None,
            next_tools_waiter_id: 1,
            pending_tools_waiters: Vec::new(),
            connection_tx,
            #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
            laravel_toolbar,
            #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
            toolbar_visible,
            #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
            toolbar_area,
            #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
            _toolbar_subs,
        };
        if host.wants_session {
            host.transport = Some(crate::panel_session::PanelSessions::transport(cx));
            host.open_session(cx);
        }
        host
    }

    /// The address, credentials and origins of the page for `session` (`None`: no bridge).
    fn plan_view(config: &WebPanelConfig, session: Option<&SessionSnapshot>) -> ViewPlan {
        let bridge_url = session.map(SessionSnapshot::base_url);
        let parts = session
            .zip(bridge_url.as_deref())
            .map(|(session, url)| (url, session.bearer_token.as_str()));
        let (target_url, attach_bridge_credentials) = config.resolve_target_url(parts);
        let hub_url = page_hub_origin();
        let target_url = if attach_bridge_credentials {
            with_hub_param(target_url, hub_url.as_deref())
        } else {
            target_url
        };
        ViewPlan {
            target_url,
            attach_bridge_credentials,
            bridge_origin: config.credential_origin(bridge_url.as_deref()),
            bridge_url,
            bridge_token: session.map(|session| session.bearer_token.clone()),
            hub_url,
        }
    }

    /// Makes the page's surface for `plan` (`None`: no page yet), with the panel's network
    /// policy, origin pin, console prefix and WebMCP bootstrap, and subscribes to it.
    #[expect(
        clippy::too_many_arguments,
        reason = "everything a panel view is made of"
    )]
    fn make_surface(
        config: &WebPanelConfig,
        plan: Option<&ViewPlan>,
        webmcp_console_prefix: &str,
        webmcp_invoke_key: &str,
        card_clip: &conn_ui::chrome::CardClip,
        tokens: &Tokens,
        scale: f32,
        cx: &mut Context<'_, Self>,
    ) -> (Entity<IsolatedSurface>, Subscription) {
        let target_url = plan.map(|plan| plan.target_url.clone()).unwrap_or_default();
        let bridge_url = plan.and_then(|plan| plan.bridge_url.clone());
        // The page reaches its exact mounted origin and its own bridge, and nothing else: Chromium
        // refuses every other request before it leaves.
        let panel_policy = PanelNetworkPolicy::for_panel(config, bridge_url.as_deref());
        let profile = panel_profile(&panel_policy, &config.id);
        let network_policy: Arc<dyn conn_web::RequestPolicy> = Arc::new(panel_policy);
        let ax_id = format!("web-panel-{}", config.id);
        let annotator_id = format!("web-panel.{}.{}", config.id, cx.entity_id().as_u64());
        let label = config.label.clone();
        let expected_origin = super::addons::origin_of_url(&target_url);
        let bootstrap_origin = expected_origin.clone();
        let bootstrap_prefix = webmcp_console_prefix.to_owned();
        let bootstrap_invoke_key = webmcp_invoke_key.to_owned();
        let console_prefix = webmcp_console_prefix.to_owned();
        let token = plan.and_then(|plan| plan.bridge_token.clone());
        let panel_id = config.id.clone();
        let is_preview_route = config.is_preview_route;
        let card_clip = card_clip.clone();
        let tokens = tokens.clone();
        let surface = cx.new(|cx| {
            // Every host of this panel id shares the panel's own profile, but a static page its
            // own bridge serves gets one of its own; no other page uses either.
            let mut surface = IsolatedSurface::new_url_scaled(
                target_url,
                profile,
                ax_id,
                label.clone(),
                card_clip,
                tokens,
                scale,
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
                    panel_id,
                    is_preview_route,
                    token.as_deref(),
                ),
            );
            // The panel never leaves the origin it was made with, whatever it clicks or follows,
            // and its page loads nothing beyond that origin and its bridge.
            surface.set_navigation_origin(expected_origin);
            surface.set_request_policy(network_policy);
            surface.set_console_prefix(console_prefix);
            // The WebMCP bootstrap runs before the page's own scripts in documents of exactly the
            // panel's origin, and nowhere else. Authorized bridge credentials are queued alongside
            // it (still strictly origin- and top-frame-pinned) so Service-Worker-cached remote
            // panels have their bridge before their first boot fetch.
            if let Some(origin) = bootstrap_origin {
                let mut source =
                    build_webmcp_bootstrap_js(&origin, &bootstrap_prefix, &bootstrap_invoke_key);
                if let Some(bridge_js) =
                    plan.and_then(|plan| build_document_start_bridge_js(&origin, plan))
                {
                    source.push('\n');
                    source.push_str(&bridge_js);
                }
                surface.set_document_start_script(origin, source);
            }
            surface
        });
        let sub = cx.subscribe(&surface, |this, _, event: &SurfaceEvent, cx| {
            this.surface_event(event, cx);
        });
        (surface, sub)
    }

    fn surface_event(&mut self, event: &SurfaceEvent, cx: &mut Context<'_, Self>) {
        match event {
            SurfaceEvent::UserInput { typed } => {
                self.inputs += 1;
                let first = if *typed {
                    self.page_use.type_text()
                } else {
                    self.page_use.touch()
                };
                if first {
                    // The tab becomes this Mac's.
                    cx.emit(WebPanelEvent::AddressChanged);
                }
                self.notify_nodes_input(cx);
            }
            SurfaceEvent::PageLoaded { .. } | SurfaceEvent::LoadFailed(_) => {
                // A new document, or none: the old document's Nodes selection ends.
                self.revoke_nodes("Panel navigated", cx);
            }
            _ => {}
        }
        match event {
            SurfaceEvent::PageLoaded { url } => {
                self.page_loaded = true;
                self.load_failure = None;
                let by_itself = self.page_use.document_started();
                self.address = Some(url.clone());
                cx.emit(WebPanelEvent::AddressChanged);
                if by_itself {
                    self.show_route(cx);
                }
                // The user went on from it, or it is there now.
                self.route = None;
                let expected = super::addons::origin_of_url(&self.target_url);
                if expected.is_some() && super::addons::origin_of_url(url) != expected {
                    self.live_tools = None;
                }
                self.push_bridge(url, cx);
                self.push_page_state(cx);
                self.flush_pending_tool_calls(cx);
                self.flush_pending_notices(cx);
                self.sync_preview_handles(cx);
                self.schedule_tools_waiter_flush(cx);
                self.record_page(cx);
                cx.emit(WebPanelEvent::PageChanged);
            }
            SurfaceEvent::LoadFailed(failure) => {
                self.load_failed(failure.clone(), cx);
                self.record_page(cx);
            }
            SurfaceEvent::AddressChanged { url } => self.address_changed(url, cx),
            SurfaceEvent::OpenTab(request) => cx.emit(WebPanelEvent::OpenTab {
                url: request.url.clone(),
                background: request.background,
            }),
            SurfaceEvent::Message(value) => self.handle_surface_message(value, cx),
            SurfaceEvent::Reattached(record) => self.page_reattached(record.clone(), cx),
            SurfaceEvent::ReattachFailed => {
                // Nothing the old document was granted survives, even while parked.
                self.recovered = None;
                self.revoke_nodes("Panel navigated", cx);
                self.live_tools = None;
                self.record_page(cx);
            }
            SurfaceEvent::UserInput { .. } => {}
        }
    }

    // -----------------------------------------------------------------------------------------
    // The bridge session
    // -----------------------------------------------------------------------------------------

    /// The session configuration this panel wants now, with its page's record.
    fn session_config(&self, cx: &gpui_kit::App) -> SessionConfig {
        let bridge_origin = self.session.as_ref().map(SessionSnapshot::base_url);
        let bridge = self.config.bridge_config();
        let api_send = super::web_host_bridge::bridge_enabled(&bridge.capabilities);
        let record = self.surface.read(cx).page_record();
        let fingerprint = self.host_fingerprint(bridge_origin.as_deref());
        SessionConfig {
            panel_id: self.config.id.clone(),
            registration_id: Some(self.config.id.clone()),
            is_remote: self
                .config
                .external_url
                .as_deref()
                .is_some_and(|url| !super::addons::is_loopback_url(url)),
            mounted_origin: bridge.allowed_origins.iter().next().cloned(),
            static_root: bridge
                .static_roots
                .get(&self.config.id)
                .map(|root| root.root_dir.clone()),
            entry_rel_path: bridge
                .static_roots
                .get(&self.config.id)
                .map(|root| root.entry_rel_path.clone()),
            capabilities: conn_panel_service_proto::SessionCapabilities { api_send },
            context_key: Some(self.context_key()),
            upstream_key: Some(self.upstream_key()),
            upstream_connected: self.connection_tx.borrow().is_some(),
            orbit_tasks_status: self.orbit_status(),
            observe_api_responses: self.observes_api_responses(),
            requests_store_trusted: bridge.requests_store.is_some(),
            requests_store_root: bridge
                .requests_store
                .as_deref()
                .and_then(std::path::Path::parent)
                .map(|dir| {
                    if dir.file_name().is_some_and(|name| name == "panel-requests") {
                        dir.parent().map_or_else(|| dir.to_path_buf(), Into::into)
                    } else {
                        dir.to_path_buf()
                    }
                }),
            requests_origin: bridge.requests_origin.clone(),
            requests_scope: self.requests_scope_config(),
            mcp_store_path: None,
            mcp_context: self.mcp_context.clone(),
            mcp_editor_visible: self.mcp_visible,
            nodes_route: bridge.nodes.as_ref().and_then(|nodes| {
                conn_panel_service_proto::OrbitRoute::new(
                    nodes.route.project_id,
                    nodes.route.instance_id,
                )
            }),
            owner_panel_key: Some(self.owner_panel_key.clone()),
            host_compat_fingerprint: Some(fingerprint),
            cef_page_id: record.as_ref().map(|record| record.page.0),
            cef_document_id: record
                .as_ref()
                .and_then(|record| record.document.map(|document| document.0)),
            cef_nav_seq: record.as_ref().map(|record| record.nav_seq),
            cef_host_incarnation: record
                .as_ref()
                .and_then(|record| record.incarnation)
                .map(crate::panel_service::cef_incarnation),
            webmcp_console_prefix: Some(self.webmcp_console_prefix.clone()),
            webmcp_invocation_key: Some(conn_panel_service_proto::WebMcpInvocationKey(
                self.webmcp_invoke_key.clone(),
            )),
        }
    }

    /// The host compatibility fingerprint of this panel mounted at `bridge_origin`.
    fn host_fingerprint(&self, bridge_origin: Option<&str>) -> String {
        crate::panel_service::HostCompatInputs::for_config(&self.config, bridge_origin)
            .fingerprint()
    }

    fn context_key(&self) -> String {
        format!(
            "{}|{}|{}",
            self.context.owner_key,
            self.context.thread_id.as_deref().unwrap_or_default(),
            self.context.project_id.as_deref().unwrap_or_default()
        )
    }

    /// The upstream the panel relays to: its owner's environment, stable across restarts.
    fn upstream_key(&self) -> String {
        self.context
            .environment_id
            .clone()
            .unwrap_or_else(|| self.context.owner_key.clone())
    }

    fn orbit_status(&self) -> conn_panel_service_proto::OrbitTasksStatus {
        use conn_desktop::orbit::realtime::TasksLiveStatus;
        match self
            .orbit_tasks
            .as_ref()
            .and_then(|runtime| runtime.live_status())
            .map(|rx| *rx.borrow())
        {
            Some(TasksLiveStatus::Live) => conn_panel_service_proto::OrbitTasksStatus::Live,
            Some(TasksLiveStatus::Connecting) => {
                conn_panel_service_proto::OrbitTasksStatus::Connecting
            }
            _ => conn_panel_service_proto::OrbitTasksStatus::Polling,
        }
    }

    fn observes_api_responses(&self) -> bool {
        #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
        return self.laravel_toolbar.is_some();
        #[cfg(not(all(feature = "panel-api", feature = "panel-web-toolbar")))]
        false
    }

    fn requests_scope_config(&self) -> Option<conn_panel_service_proto::RequestsScopeConfig> {
        #[cfg(feature = "panel-api")]
        return self
            .context
            .requests_scope
            .as_ref()
            .and_then(requests_scope_config);
        #[cfg(not(feature = "panel-api"))]
        None
    }

    /// Asks for this panel's session: the one an earlier Conn left (recovered after the
    /// coalesced recovery pass) or a new one. The page is made when it is there.
    fn open_session(&mut self, cx: &mut Context<'_, Self>) {
        if !self.wants_session {
            // A closed tab never asks again (a late reply or a lost service included).
            return;
        }
        self.session_generation += 1;
        self.session_opening = true;
        let generation = self.session_generation;
        let config = self.session_config(cx);
        let host = cx.entity().downgrade();
        crate::panel_session::PanelSessions::open(
            config,
            host.clone(),
            move |result, cx| {
                let _ = host.update(cx, |host, cx| {
                    if host.session_generation != generation {
                        // Superseded: a newer request answers for this host.
                        if let Ok((snapshot, _)) = result {
                            crate::panel_session::PanelSessions::close(snapshot.session_id, cx);
                        }
                        return;
                    }
                    host.session_opening = false;
                    match result {
                        Ok((snapshot, recovered)) => host.session_ready(snapshot, recovered, cx),
                        Err(why) => {
                            log::warn!("the panel's bridge session could not open: {why}");
                        }
                    }
                });
            },
            cx,
        );
    }

    /// The session is there: a recovered one keeps its page when its host still fits, a new one
    /// gets a new view.
    fn session_ready(
        &mut self,
        snapshot: SessionSnapshot,
        recovered: bool,
        cx: &mut Context<'_, Self>,
    ) {
        if recovered {
            let fits = snapshot.config.host_compat_fingerprint.as_deref()
                == Some(self.host_fingerprint(Some(&snapshot.base_url())).as_str());
            if !fits {
                // The panel's host changed since: the session (and the page it served) end.
                if let (Some(incarnation), Some(page)) = (
                    snapshot.config.cef_host_incarnation,
                    snapshot.config.cef_page_id,
                ) {
                    close_recorded_page(incarnation, page, cx);
                }
                crate::panel_session::PanelSessions::close(snapshot.session_id, cx);
                self.open_session(cx);
                return;
            }
            crate::panel_session::PanelSessions::adopt(
                snapshot.session_id,
                Some(&self.owner_panel_key),
                cx,
            );
            // The page's WebMCP bootstrap was made with these: keep them.
            if let Some(prefix) = snapshot.config.webmcp_console_prefix.clone() {
                self.webmcp_console_prefix = prefix;
            }
            if let Some(key) = snapshot.config.webmcp_invocation_key.clone() {
                self.webmcp_invoke_key = key.0;
            }
            self.recovered = Some(snapshot.config.clone());
        }
        self.session = Some(snapshot);
        self.session_suspended = false;
        // The reply being handled came on the hub's connection: the session is attached there.
        self.session_link = crate::panel_session::PanelSessions::connection(cx);
        self.replace_view(cx);
        // The service holds this Conn's configuration now (keeping the recorded page until
        // the view decides).
        self.update_session(cx);
        self.start_upstream_pump(cx);
    }

    /// Rebuilds the page's view for the current session: the static URL and request policy,
    /// loopback query credentials, or a remote origin's `setBridge` and WebMCP bootstrap. A
    /// recovered session's view takes over the recorded page instead of loading.
    fn replace_view(&mut self, cx: &mut Context<'_, Self>) {
        let plan = Self::plan_view(&self.config, self.session.as_ref());
        let (surface, sub) = Self::make_surface(
            &self.config,
            Some(&plan),
            &self.webmcp_console_prefix,
            &self.webmcp_invoke_key,
            &self.card_clip,
            &self.tokens,
            self.scale,
            cx,
        );
        let visible = self.surface.read(cx).is_visible();
        surface.update(cx, |surface, cx| {
            surface.set_visible(visible, cx);
            if let Some(recorded) = &self.recovered
                && let (Some(incarnation), Some(page)) =
                    (recorded.cef_host_incarnation, recorded.cef_page_id)
            {
                let incarnation = conn_web::ipc::ProcessIncarnation {
                    pid: incarnation.pid,
                    start_time_us: incarnation.start_time_us,
                };
                surface.reattach_page(incarnation, conn_web_proto::PageId(page));
                if !visible {
                    // A parked panel won't get layout bounds before the host evicts orphans.
                    surface.make_view_while_hidden(HIDDEN_PAGE_BOUNDS, cx);
                }
            } else {
                // No attach will resolve this record. Let the next load record its own page.
                self.recovered = None;
            }
        });
        // The placeholder a panel shows until its first session had no page: nothing of it is
        // reset. Replacing a view that had one starts its page over.
        let had_page = !self.target_url.is_empty();
        self.attach_bridge_credentials = plan.attach_bridge_credentials;
        self.bridge_origin = plan.bridge_origin;
        self.target_url = plan.target_url;
        self.surface = surface;
        self._surface_sub = sub;
        if had_page {
            self.page_loaded = false;
            self.load_failure = None;
            self.address = None;
            self.control_attached = false;
            #[cfg(any(test, feature = "test-support"))]
            if let Some(pages) = cx.try_global::<TestPanelPages>() {
                self.page_loaded = pages.loaded;
            }
        }
        #[cfg(any(test, feature = "test-support"))]
        {
            self.views_for_test += 1;
        }
        self.show_route(cx);
        self.sync_preview_handles(cx);
        cx.notify();
    }

    /// The recovered page was taken over: grants continue only when it still shows the
    /// document recorded.
    fn page_reattached(
        &mut self,
        record: crate::isolated_surface::PageRecord,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(recorded) = self.recovered.take() else {
            return;
        };
        let live = crate::panel_service::LivePage {
            document: record.document.map(|document| document.0),
            nav_seq: record.nav_seq,
        };
        let continuity = crate::panel_service::page_continuity(
            &recorded,
            record
                .incarnation
                .map(crate::panel_service::cef_incarnation),
            Some(live),
        );
        self.page_loaded = true;
        self.load_failure = None;
        let url = self.target_url.clone();
        // The live address, a same-document route (`#/tasks`) included: the page was not
        // loaded again, so the configured URL is only a fallback.
        self.address = Some(if record.url.is_empty() {
            url.clone()
        } else {
            record.url
        });
        match continuity {
            crate::panel_service::PageContinuity::Unchanged => {
                // The same document: Nodes stays live, WebMCP keeps its key and reports its
                // catalog again without a synthesized load.
                self.surface
                    .read(cx)
                    .run_js(&build_webmcp_reannounce_js(&self.webmcp_invoke_key));
            }
            crate::panel_service::PageContinuity::Navigated
            | crate::panel_service::PageContinuity::Replace => {
                self.revoke_nodes("Panel navigated", cx);
                self.live_tools = None;
                self.push_bridge(&url, cx);
            }
        }
        self.push_page_state(cx);
        self.flush_pending_tool_calls(cx);
        self.flush_pending_notices(cx);
        self.schedule_tools_waiter_flush(cx);
        self.show_route(cx);
        self.sync_preview_handles(cx);
        self.record_page(cx);
        cx.emit(WebPanelEvent::PageChanged);
    }

    /// Records the page, its document and navigation in the session; a change of what was
    /// recorded revokes the old document's Nodes lease in the service in the same step.
    fn record_page(&mut self, cx: &mut Context<'_, Self>) {
        self.update_session(cx);
    }

    /// The configuration the panel wants the service to hold now.
    fn wanted_config(&self, cx: &gpui_kit::App) -> SessionConfig {
        let mut config = self.session_config(cx);
        if let Some(recorded) = &self.recovered {
            // Until the view decides, the page recorded stays recorded.
            config.cef_page_id = recorded.cef_page_id;
            config.cef_document_id = recorded.cef_document_id;
            config.cef_nav_seq = recorded.cef_nav_seq;
            config.cef_host_incarnation = recorded.cef_host_incarnation;
        }
        config
    }

    /// The attached session's id: `None` while there is none, or while it is suspended.
    fn attached_session(&self) -> Option<BridgeSessionId> {
        self.session
            .as_ref()
            .filter(|_| !self.session_suspended)
            .map(|session| session.session_id)
    }

    /// Sends `make`'s session command on the session's connection only, with its reply to
    /// [`WebPanelHost::session_reply`]. Nothing is sent while suspended or once that connection
    /// ended: the reattachment carries the configuration the panel wants then.
    fn session_request(
        &self,
        session_id: BridgeSessionId,
        make: impl FnOnce(conn_panel_service_proto::RequestId) -> ShellToService + 'static,
        cx: &mut Context<'_, Self>,
    ) {
        let host = cx.entity().downgrade();
        let sent = crate::panel_session::PanelSessions::request_on(
            self.session_link,
            make,
            move |reply, cx| {
                let _ = host.update(cx, |host, cx| host.session_reply(session_id, reply, cx));
            },
            cx,
        );
        if sent.is_err() {
            log::debug!("panel session {session_id:?}: its connection ended; not updated");
        }
    }

    /// Sends the configuration the panel wants now.
    fn update_session(&mut self, cx: &mut Context<'_, Self>) {
        let Some(session_id) = self.attached_session() else {
            return;
        };
        let config = self.wanted_config(cx);
        self.session_request(
            session_id,
            move |request_id| ShellToService::UpdateSession {
                request_id,
                session_id,
                config,
            },
            cx,
        );
    }

    /// An answer to an update: the configuration the service holds, or why it refused it.
    fn session_reply(
        &mut self,
        session_id: BridgeSessionId,
        reply: crate::panel_session::Reply,
        cx: &mut Context<'_, Self>,
    ) {
        if self.session.as_ref().map(|s| s.session_id) != Some(session_id) {
            return;
        }
        match reply {
            crate::panel_session::Reply::Session(snapshot) => self.session = Some(snapshot),
            crate::panel_session::Reply::Error {
                code: Some(conn_panel_service_proto::ErrorCode::RequestsScopeAmbiguous),
                ..
            } => self.replace_session(cx),
            crate::panel_session::Reply::Error {
                code: Some(conn_panel_service_proto::ErrorCode::UnknownSession),
                ..
            } => self.session_lost(cx),
            _ => {}
        }
    }

    /// The session holds the project under another environment: only this panel gets a new
    /// session (a new bearer) and a new view.
    fn replace_session(&mut self, cx: &mut Context<'_, Self>) {
        if let Some(session) = self.session.take() {
            crate::panel_session::PanelSessions::close_on(
                self.session_link.take(),
                session.session_id,
                None,
                cx,
            );
        }
        self.session_suspended = false;
        self.stop_upstream_pump();
        self.recovered = None;
        self.open_session(cx);
    }

    /// The service died or ended the session: only this bridge-backed panel replaces its view,
    /// on a new session (starting the service again).
    pub(crate) fn session_lost(&mut self, cx: &mut Context<'_, Self>) {
        if !self.wants_session {
            return;
        }
        if let Some(session) = self.session.take() {
            crate::panel_session::PanelSessions::forget_session(session.session_id, cx);
        }
        self.session_suspended = false;
        self.session_link = None;
        self.stop_upstream_pump();
        self.recovered = None;
        self.live_tools = None;
        self.open_session(cx);
    }

    /// The connection to the service ended; the service may still hold the session through its
    /// grace. The session and the page stay as they are (no new view), but nothing names the
    /// session to the service until it is attached again: the upstream pump stops (cancelling
    /// its server streams) and every session command is held back.
    pub(crate) fn link_lost(&mut self, _cx: &mut Context<'_, Self>) {
        if self.session.is_none() {
            return;
        }
        self.session_suspended = true;
        self.session_link = None;
        self.stop_upstream_pump();
    }

    /// Whether the session waits to be attached again after its connection ended.
    #[must_use]
    pub fn session_suspended(&self) -> bool {
        self.session_suspended
    }

    /// The same service answered on `connection` after the link ended: attach `session_id`
    /// again in place, keeping the page. The record the host kept decides first, since an
    /// attachment with a configuration overwrites what the service recorded: another owner's
    /// session is only forgotten; a session whose host no longer fits is closed. The
    /// attachment carries the configuration the panel wants now, so the service applies it
    /// before it runs the calls its pages queued during the grace (a call made under another
    /// context gets `409 context_changed`).
    pub(crate) fn reattach(
        &mut self,
        session_id: BridgeSessionId,
        connection: crate::panel_service::ConnectionId,
        cx: &mut Context<'_, Self>,
    ) {
        let held = self.session.clone().filter(|session| {
            self.wants_session && self.session_suspended && session.session_id == session_id
        });
        let Some(existing) = held else {
            // Given up while the link was down (the tab closed): an orphan on this service.
            crate::panel_session::PanelSessions::close_on(
                Some(connection),
                session_id,
                Some(cx.entity().downgrade()),
                cx,
            );
            return;
        };
        if existing.config.owner_panel_key.as_deref() != Some(self.owner_panel_key.as_str()) {
            // Someone else's: never closed, never taken over. Only the record goes.
            self.session_lost(cx);
            return;
        }
        let fits = existing.config.host_compat_fingerprint.as_deref()
            == Some(self.host_fingerprint(Some(&existing.base_url())).as_str());
        if !fits {
            self.session = None;
            crate::panel_session::PanelSessions::close_on(Some(connection), session_id, None, cx);
            self.session_lost(cx);
            return;
        }
        let generation = self.session_generation;
        let config = self.wanted_config(cx);
        let sent_config = config.clone();
        let base_url = existing.base_url();
        let host = cx.entity().downgrade();
        let answer_host = host.clone();
        let sent = crate::panel_session::PanelSessions::request_on(
            Some(connection),
            move |request_id| ShellToService::AttachSession {
                request_id,
                session_id,
                config: Some(config),
            },
            move |reply, cx| {
                let attach = Reattach {
                    session_id,
                    generation,
                    connection,
                    base_url,
                    sent_config,
                };
                let Some(entity) = answer_host.upgrade() else {
                    Reattach::host_gone(&attach, reply, answer_host, cx);
                    return;
                };
                entity.update(cx, |host, cx| host.reattached(&attach, reply, cx));
            },
            cx,
        );
        if sent.is_err() {
            // The connection ended again: the next one tries again.
            crate::panel_session::PanelSessions::reattach_later(session_id, host, cx);
        }
    }

    /// The answer to a reattachment.
    fn reattached(
        &mut self,
        attach: &Reattach,
        reply: crate::panel_session::Reply,
        cx: &mut Context<'_, Self>,
    ) {
        let session_id = attach.session_id;
        match reply {
            crate::panel_session::Reply::Session(snapshot) => {
                let current = self.wants_session
                    && self.session_suspended
                    && self.session_generation == attach.generation
                    && self.session_id() == Some(session_id)
                    && snapshot.session_id == session_id
                    && snapshot.base_url() == attach.base_url;
                if !current {
                    // Closed, dropped or superseded meanwhile, or its bridge moved: the session
                    // is closed where it was attached, and never resurrected.
                    crate::panel_session::PanelSessions::close_on(
                        Some(attach.connection),
                        session_id,
                        None,
                        cx,
                    );
                    if self.wants_session && self.session_id() == Some(session_id) {
                        self.session = None;
                        self.session_lost(cx);
                    }
                    return;
                }
                crate::panel_session::PanelSessions::register(
                    session_id,
                    cx.entity().downgrade(),
                    cx,
                );
                self.session_suspended = false;
                self.session_link = Some(attach.connection);
                self.session = Some(snapshot);
                self.start_upstream_pump(cx);
                // Whatever changed while the attachment was under way goes now.
                if self.wanted_config(cx) != attach.sent_config {
                    self.update_session(cx);
                }
                // What the page had to say while the link was down never arrived.
                cx.emit(WebPanelEvent::PageChanged);
            }
            crate::panel_session::Reply::Error { code: None, .. } => {
                // The connection ended before the answer: the next one tries again.
                crate::panel_session::PanelSessions::reattach_later(
                    session_id,
                    cx.entity().downgrade(),
                    cx,
                );
            }
            _ => {
                // The service refused it (unknown, ambiguous scope...): only this panel starts
                // over.
                crate::panel_session::PanelSessions::forget_session(session_id, cx);
                if self.session_id() == Some(session_id) {
                    self.session = None;
                    self.session_lost(cx);
                }
            }
        }
    }

    /// The session's id, while it has one.
    #[must_use]
    pub fn session_id(&self) -> Option<BridgeSessionId> {
        self.session.as_ref().map(|session| session.session_id)
    }

    /// Performs a page's forwarded `/conn/*` request. A host action is the app's; Conn calls run
    /// on the owner's connection. The answer goes back to the service.
    pub(crate) fn forward(
        &mut self,
        forward_id: conn_panel_service_proto::ForwardedRequestId,
        keys: ForwardKeys,
        request: conn_panel_service_proto::ForwardKind,
        handle: crate::panel_service::ReplyHandle,
        cx: &mut Context<'_, Self>,
    ) {
        use conn_panel_service_proto::{ForwardKind, ForwardOutcome};
        // Only ever back on the connection the request came on: after it ended, the answer is
        // dropped (a later service may number its forwards from 1 again).
        let reply =
            move |outcome: ForwardOutcome,
                  transport: &Arc<dyn crate::panel_session::ServiceTransport>| {
                let _ = transport.send_on(
                    handle.connection(),
                    ShellToService::ForwardReply {
                        forward_id,
                        outcome,
                    },
                );
            };
        let transport = crate::panel_session::PanelSessions::transport(cx);
        let stale =
            |key: &Option<String>, current: String| key.as_ref().is_some_and(|key| *key != current);
        if self.session_suspended
            || self.session_link != Some(handle.connection())
            || stale(&keys.upstream_key, self.upstream_key())
            || stale(&keys.context_key, self.context_key())
        {
            reply(
                ForwardOutcome::Forbidden {
                    message: "Panel context changed".into(),
                },
                &transport,
            );
            return;
        }
        let capabilities = self.config.bridge_config().capabilities;
        match request {
            ForwardKind::HostAction { action } => {
                let Some(action) = super::web_host_bridge::host_action_from_wire(&action) else {
                    reply(
                        ForwardOutcome::BadRequest {
                            message: "Invalid host action".into(),
                        },
                        &transport,
                    );
                    return;
                };
                let outcome =
                    match super::web_host_bridge::validate_host_action(&capabilities, &action) {
                        Ok(()) => {
                            cx.emit(WebPanelEvent::HostAction(action));
                            ForwardOutcome::Ok {
                                result: Value::Null,
                            }
                        }
                        Err((403, message)) => ForwardOutcome::Forbidden {
                            message: message.to_owned(),
                        },
                        Err((_, message)) => ForwardOutcome::BadRequest {
                            message: message.to_owned(),
                        },
                    };
                reply(outcome, &transport);
            }
            ForwardKind::Rpc { method, payload } => {
                if !super::web_host_bridge::is_conn_rpc_allowed(&capabilities, &method, &payload) {
                    reply(
                        ForwardOutcome::Forbidden {
                            message: "Method not allowed for panels".into(),
                        },
                        &transport,
                    );
                    return;
                }
                let Some(connection) = self.connection_tx.borrow().clone() else {
                    reply(ForwardOutcome::NoConnection, &transport);
                    return;
                };
                let transport = Arc::downgrade(&transport);
                conn_ui::RT.spawn(async move {
                    let outcome = client_outcome(connection.call_json(&method, payload).await);
                    if let Some(transport) = transport.upgrade() {
                        reply(outcome, &transport);
                    }
                });
            }
            ForwardKind::PullRequestDiff { input } => {
                let input = match serde_json::to_value(&input)
                    .and_then(serde_json::from_value::<conn_contract::PullRequestDiffInput>)
                {
                    Ok(input) => input,
                    Err(err) => {
                        reply(
                            ForwardOutcome::BadRequest {
                                message: format!("Invalid pull request diff input: {err}"),
                            },
                            &transport,
                        );
                        return;
                    }
                };
                let Some(connection) = self.connection_tx.borrow().clone() else {
                    reply(ForwardOutcome::NoConnection, &transport);
                    return;
                };
                let transport = Arc::downgrade(&transport);
                conn_ui::RT.spawn(async move {
                    let outcome =
                        client_outcome(connection.pull_request_diff_page(input).await.and_then(
                            |page| {
                                serde_json::to_value(page).map_err(conn_client::ClientError::from)
                            },
                        ));
                    if let Some(transport) = transport.upgrade() {
                        reply(outcome, &transport);
                    }
                });
            }
        }
    }

    /// An `/api/send` response the session observed, for the docked toolbar.
    pub(crate) fn api_response_observed(
        &mut self,
        method: String,
        url: String,
        response: conn_panel_service_proto::ApiResponse,
        cx: &mut Context<'_, Self>,
    ) {
        #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
        if let Some(toolbar) = &self.laravel_toolbar
            && let Some(response) = api_response(response)
        {
            toolbar.update(cx, |bar, cx| {
                bar.receive_http_response(&method, &url, &response, cx)
            });
            let visible = toolbar.read(cx).is_visible();
            if self.toolbar_visible != visible {
                self.toolbar_visible = visible;
                cx.notify();
            }
        }
        #[cfg(not(all(feature = "panel-api", feature = "panel-web-toolbar")))]
        let _ = (method, url, response, cx);
    }

    /// Relays the owner's server refreshes and shell updates and the Orbit Tasks feed to the
    /// session's `/conn/events` streams, for a panel holding the bridge switch.
    fn start_upstream_pump(&mut self, cx: &mut Context<'_, Self>) {
        self.stop_upstream_pump();
        let (Some(session_id), Some(link)) = (self.attached_session(), self.session_link) else {
            return;
        };
        if !super::web_host_bridge::bridge_enabled(&self.config.bridge_config().capabilities) {
            return;
        }
        // Nothing to relay without the owner's connection or the Orbit Tasks feed.
        if self.connection_tx.borrow().is_none() && self.orbit_tasks.is_none() {
            return;
        }
        let transport = Arc::downgrade(&crate::panel_session::PanelSessions::transport(cx));
        let connection = self.connection_tx.subscribe();
        let orbit_tasks = self.orbit_tasks.clone();
        let (stop, stopped) = oneshot::channel();
        // Detached: it ends on its own once `stop` goes, after cancelling its streams.
        drop(conn_ui::RT.spawn(upstream_pump(
            session_id,
            link,
            transport,
            connection,
            orbit_tasks,
            stopped,
        )));
        self.upstream_stop = Some(stop);
    }

    /// Ends the upstream pump cooperatively: it cancels its server streams and returns.
    fn stop_upstream_pump(&mut self) {
        drop(self.upstream_stop.take());
    }

    fn notify_nodes_input(&self, cx: &mut Context<'_, Self>) {
        if let Some(session_id) = self.attached_session() {
            crate::panel_session::PanelSessions::send_on(
                self.session_link,
                ShellToService::NotifyNodesUserInput {
                    session_id,
                    input_monotonic_ms: conn_web::monotonic_clock_ms(),
                },
                cx,
            );
        }
    }

    fn revoke_nodes(&self, reason: &str, cx: &mut Context<'_, Self>) {
        if let Some(session_id) = self.attached_session() {
            self.revoke_nodes_for(session_id, reason, cx);
        }
    }

    /// Updates the owner's live `Connection`: the session learns whether it is connected (its
    /// pages get a `connection` event), forwarded calls and streams use the new one, and a
    /// parked panel keeps its own owner's connection.
    pub fn set_connection(
        &mut self,
        connection: Option<conn_client::Connection>,
        cx: &mut Context<'_, Self>,
    ) {
        let changed = self.connection_tx.send_if_modified(|current| {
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
        if changed && !self.session_suspended {
            self.update_session(cx);
            if self.upstream_stop.is_none() {
                self.start_upstream_pump(cx);
            }
        }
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

    /// The panel's ledger key (`owner \u{1f} panel id`).
    #[must_use]
    pub fn owner_panel_key(&self) -> &str {
        &self.owner_panel_key
    }

    /// The page the panel controls and a handle on its commands, for an update handover.
    #[must_use]
    pub fn handover_page(
        &self,
        cx: &gpui_kit::App,
    ) -> Option<(conn_web_proto::PageId, conn_web::proxy::PageClient)> {
        self.surface.read(cx).handover_page()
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
            &self.card_clip,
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
        cx.emit(WebPanelEvent::AddressChanged);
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

    /// The route this panel went to on this Mac, below the address it was made with, so the
    /// bundled, hosted and preview copies of one panel name a route alike. `None` for a panel that
    /// only shows its own start, or what another Mac gave it.
    #[must_use]
    pub fn own_route(&self) -> Option<String> {
        let address = self.address.as_deref()?;
        self.page_use
            .is_used()
            .then(|| route_below(&self.target_url, address))?
    }

    /// Goes to the `route` another Mac moved this tab to. Only the panel's own origin is reached.
    /// A panel with typed text stays: loading over it would lose the text.
    pub fn follow_route(&mut self, route: &str, cx: &mut Context<'_, Self>) {
        self.route = Some(route.to_owned());
        self.show_route(cx);
    }

    fn show_route(&mut self, cx: &mut Context<'_, Self>) {
        // A panel without a page yet comes back here once its session or its old page is there.
        if self.target_url.is_empty() || self.recovered.is_some() {
            return;
        }
        let Some(route) = self.route.take() else {
            return;
        };
        let address = self.address.as_deref().unwrap_or(&self.target_url);
        if route_below(&self.target_url, address).as_deref() == Some(route.as_str()) {
            self.page_use.follow();
        } else if self.page_use.is_unsaved() {
            self.page_use.stay_behind();
            self.route = Some(route);
        } else if let Some(url) = address_at(&self.target_url, &route) {
            self.page_use = PageUse::default();
            if self
                .surface
                .update(cx, |surface, _| surface.open_address(url))
            {
                self.page_loaded = false;
                self.live_tools = None;
            }
        }
    }

    /// An agent clicked, typed or navigated in the page through its desktop tab, which the page
    /// itself does not tell apart from its own scripts.
    pub fn used_by_agent(&mut self) {
        self.page_use.touch();
    }

    /// Whether the user or an agent here used the page.
    #[must_use]
    pub fn is_used(&self) -> bool {
        self.page_use.is_used()
    }

    /// Whether closing this panel could lose typed text or stop a call it is running.
    #[must_use]
    pub fn has_unsaved_work(&self) -> bool {
        self.page_use.is_unsaved() || self.busy()
    }

    /// Whether there is a document here, or one that an earlier Conn left may still come.
    #[must_use]
    pub fn may_have_document(&self) -> bool {
        self.page_loaded || self.session_opening || self.recovered.is_some()
    }

    /// How often the user pressed a key or button in the page. An answer of the page is out of date
    /// once this changed.
    #[must_use]
    pub fn inputs(&self) -> u64 {
        self.inputs
    }

    /// The address the page is at or loads next.
    #[cfg(any(test, feature = "test-support"))]
    pub fn page_url_for_test(&self, cx: &gpui_kit::App) -> String {
        public_panel_url(self.surface.read(cx).page_url_for_test())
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

    /// Takes the page deliveries since the last call, including each visibility value.
    #[cfg(any(test, feature = "test-support"))]
    pub fn take_deliveries_for_test(&self) -> Vec<&'static str> {
        std::mem::take(&mut *self.deliveries_for_test.borrow_mut())
    }

    /// The theme the page has now, as [`Self::push_theme`] sends it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn theme_for_test(&self) -> Value {
        theme_payload(&self.tokens)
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
        let scope_changed = self.context.requests_scope != context.requests_scope;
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
        // A new context key revokes the Nodes selection in the service; a new project there
        // goes through `UpdateRequestsScope`, which may need a new session.
        #[cfg(feature = "panel-api")]
        if scope_changed {
            self.update_requests_scope(cx);
        }
        self.update_session(cx);
    }

    /// Moves the session's saved requests to the context's project. A session holding the same
    /// project id under another environment refuses (`RequestsScopeAmbiguous`): only this panel
    /// then gets a new session and view.
    #[cfg(feature = "panel-api")]
    fn update_requests_scope(&mut self, cx: &mut Context<'_, Self>) {
        let Some(session_id) = self.attached_session() else {
            // A suspended session gets the scope with its reattachment.
            return;
        };
        if let Some(scope) = &self.context.requests_scope
            && let Some(path) = self.config.bridge_config().requests_store
            && let Err(error) = scope.migrate_legacy(&path)
        {
            log::warn!("could not migrate saved API requests: {error}");
        }
        let scope = self.requests_scope_config();
        self.session_request(
            session_id,
            move |request_id| ShellToService::UpdateRequestsScope {
                request_id,
                session_id,
                scope,
            },
            cx,
        );
    }

    /// The context the page last received (or will receive) in `setContext`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn context_for_test(&self) -> &WebPanelContext {
        &self.context
    }

    /// What the page's own registration lets it do at its address.
    #[cfg(any(test, feature = "test-support"))]
    pub fn grants_for_test(&self) -> HashSet<String> {
        self.config
            .effective_capabilities(self.config.external_url.as_deref().unwrap_or_default())
    }

    /// The bridge address and token, as the page receives them in `setBridge`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn bridge_for_test(&self) -> Option<(String, String)> {
        self.session
            .as_ref()
            .map(|session| (session.base_url(), session.bearer_token.clone()))
    }

    /// How many views the panel has had: one, plus one per session it got.
    #[cfg(any(test, feature = "test-support"))]
    pub fn views_for_test(&self) -> usize {
        self.views_for_test
    }

    /// Whether the upstream pump runs.
    #[cfg(any(test, feature = "test-support"))]
    pub fn upstream_pumping_for_test(&self) -> bool {
        self.upstream_stop.is_some()
    }

    /// The session configuration the panel would send now.
    #[cfg(any(test, feature = "test-support"))]
    pub fn session_config_for_test(&self, cx: &gpui_kit::App) -> SessionConfig {
        self.session_config(cx)
    }

    /// Stands in for the surface taking over `page`, which an earlier Conn left with its document.
    #[cfg(any(test, feature = "test-support"))]
    pub fn taken_over_for_test(&mut self, page: u64, cx: &mut Context<'_, Self>) {
        let record = crate::isolated_surface::PageRecord {
            page: conn_web_proto::PageId(page),
            document: None,
            nav_seq: 0,
            url: String::new(),
            incarnation: None,
        };
        self.surface_event(&SurfaceEvent::Reattached(record), cx);
    }

    /// Delivers a surface event as the page's surface would.
    #[cfg(any(test, feature = "test-support"))]
    pub fn surface_event_for_test(&mut self, event: &SurfaceEvent, cx: &mut Context<'_, Self>) {
        self.surface_event(event, cx);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_test_page(&mut self, page: Arc<dyn Cdp>) {
        self.test_page = Some(page);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn surface_weak(&self) -> gpui_kit::WeakEntity<IsolatedSurface> {
        self.surface.downgrade()
    }

    /// The panel's tab closed: agent control goes at once, and the panel takes its session
    /// for itself, so nothing else closes or reuses it. The service holds a page that used its
    /// saved requests (`BeginRequestsClose` -> `RequestsCloseBegun { used }`); such a page keeps
    /// its surface until it acknowledges its last write (at most 2 s), and only then does the
    /// session close. Any other panel's session closes at once.
    pub fn tab_closed(&mut self, cx: &mut Context<'_, Self>) {
        self.tab_open = false;
        // The host is done with sessions: nothing reopens one for a closed tab.
        self.wants_session = false;
        self.session_opening = false;
        self.detach_preview();
        self.stop_upstream_pump();
        let Some(session) = self.session.take() else {
            return;
        };
        let session_id = session.session_id;
        self.session_generation += 1;
        let link = self.session_link.take();
        if std::mem::take(&mut self.session_suspended) {
            // Its connection ended: nothing goes out now. The hub closes the session when the
            // link comes back to the same service, and nowhere else.
            return;
        }
        // The flush below can outlast the connection: close only on the one this lease names.
        let lease = crate::panel_session::SessionLease::new(session_id, link);
        self.revoke_nodes_on(link, session_id, "Panel closed", cx);
        let surface = self.surface.clone();
        let cdp = self.tool_cdp(cx);
        let sent = crate::panel_session::PanelSessions::request_on(
            link,
            move |request_id| ShellToService::BeginRequestsClose {
                request_id,
                session_id,
            },
            move |reply, cx| {
                let used = matches!(
                    reply,
                    crate::panel_session::Reply::CloseBegun { used: true }
                );
                let Some(cdp) = cdp.filter(|_| used) else {
                    crate::panel_session::PanelSessions::close_lease(lease, cx);
                    drop(surface);
                    return;
                };
                let flush = cdp.send(
                    "Runtime.evaluate",
                    json!({
                        "expression": "window.__connPanel?.flushSavedRequests?.()",
                        "awaitPromise": true,
                        "returnByValue": true
                    }),
                );
                let timeout = cx.background_executor().timer(Duration::from_secs(2));
                cx.spawn(async move |cx| {
                    match futures::future::select(flush, timeout).await {
                        futures::future::Either::Left((Ok(reply), _))
                            if reply.pointer("/result/value") == Some(&Value::Bool(true)) => {}
                        _ => log::warn!("panel closed without acknowledging its saved requests"),
                    }
                    cx.update(|cx| {
                        crate::panel_session::PanelSessions::close_lease(lease, cx);
                        drop(surface);
                    });
                })
                .detach();
            },
            cx,
        );
        if sent.is_err() {
            // The connection ended under it: the hub closes the session when the link comes
            // back to the same service.
            log::debug!("panel session {session_id:?}: its connection ended before the close");
        }
    }

    fn revoke_nodes_for(
        &self,
        session_id: BridgeSessionId,
        reason: &str,
        cx: &mut Context<'_, Self>,
    ) {
        self.revoke_nodes_on(self.session_link, session_id, reason, cx);
    }

    /// Revokes the session's Nodes grants on `link` only.
    fn revoke_nodes_on(
        &self,
        link: Option<crate::panel_service::ConnectionId>,
        session_id: BridgeSessionId,
        reason: &str,
        cx: &mut Context<'_, Self>,
    ) {
        crate::panel_session::PanelSessions::send_on(
            link,
            ShellToService::RevokeNodes {
                session_id,
                reason: reason.to_owned(),
            },
            cx,
        );
    }

    fn detach_preview(&mut self) {
        self.serving.send_replace(None);
        for (_, handle) in self.preview_handles.drain(..) {
            handle.set_control(None);
            handle.set_panel_gate(None);
        }
    }

    /// Binds the session's MCP editor to the owner's scope. A linked environment's project
    /// must carry that environment's prefix; only a primary project thread binds its folder.
    pub fn bind_mcp_editor(
        &mut self,
        scope: &super::web_bridge::McpEditorScope,
        linked: bool,
        owner_environment: Option<&str>,
        cx: &mut Context<'_, Self>,
    ) {
        let context = mcp_context(&self.context, scope, linked, owner_environment);
        if self.mcp_context == context {
            return;
        }
        self.mcp_context = context.clone();
        // A suspended session gets it with its reattachment.
        let Some(session_id) = self.attached_session() else {
            return;
        };
        self.session_request(
            session_id,
            move |request_id| ShellToService::SetMcpContext {
                request_id,
                session_id,
                context,
            },
            cx,
        );
    }

    /// The MCP context the session holds, for tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn mcp_context_for_test(&self) -> Option<&conn_panel_service_proto::McpContextConfig> {
        self.mcp_context.as_ref()
    }

    /// Whether the panel's page is shown.
    #[must_use]
    pub fn is_visible(&self, cx: &gpui_kit::App) -> bool {
        self.surface.read(cx).is_visible()
    }

    pub fn set_visible(&mut self, visible: bool, cx: &mut Context<'_, Self>) {
        if self.mcp_visible != visible {
            self.mcp_visible = visible;
            // A suspended session gets it with its reattachment.
            if let Some(session_id) = self.attached_session() {
                self.session_request(
                    session_id,
                    move |request_id| ShellToService::SetMcpEditorVisible {
                        request_id,
                        session_id,
                        visible,
                    },
                    cx,
                );
            }
        }
        if visible {
            self.last_used = std::time::Instant::now();
            if self.wants_session && self.session.is_none() && !self.session_opening {
                self.open_session(cx);
            }
        }
        if self.is_visible(cx) != visible {
            self.surface
                .update(cx, |surface, cx| surface.set_visible(visible, cx));
            if self.page_loaded {
                self.push_visibility(cx);
            }
        }
    }

    /// Reloads the web panel's configured address and re-pushes theme/context once it finishes
    /// loading. A load error stays shown until the page answers; callbacks of the load before
    /// this one no longer count. This is also the error state's Retry.
    pub fn reload(&mut self, cx: &mut Context<'_, Self>) {
        #[cfg(any(test, feature = "test-support"))]
        {
            self.reloads_for_test += 1;
        }
        if self.wants_session && self.session.is_none() {
            if !self.session_opening {
                self.open_session(cx);
            }
            return;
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
        self.page_use.touch();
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
            .session
            .as_ref()
            .and_then(|session| super::addons::origin_of_url(&session.base_url()));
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

    /// The `setBridge` call for the document loaded at `loaded_url`, or `None` when it must get nothing.
    fn bridge_delivery(&self, loaded_url: &str) -> Option<String> {
        if !self.attach_bridge_credentials {
            return None;
        }
        let session = self.session.as_ref()?;
        let payload = bridge_payload(
            &session.base_url(),
            &session.bearer_token,
            page_hub_origin().as_deref(),
        );
        build_bridge_delivery_js(self.bridge_origin.as_deref(), loaded_url, &payload)
    }

    fn push_bridge(&self, loaded_url: &str, cx: &Context<'_, Self>) {
        if let Some(code) = self.bridge_delivery(loaded_url) {
            self.note_delivery("bridge");
            self.surface.read(cx).run_js(&code);
        }
    }

    fn push_page_state(&self, cx: &Context<'_, Self>) {
        self.push_theme(cx);
        self.push_context(cx);
        self.push_visibility(cx);
    }

    fn push_visibility(&self, cx: &Context<'_, Self>) {
        let surface = self.surface.read(cx);
        let visible = surface.is_visible();
        self.note_delivery(if visible {
            "visibility:true"
        } else {
            "visibility:false"
        });
        surface.run_js(&build_visibility_js(visible));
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

/// The service's saved-requests scope for the context's project: the environment and primary
/// flag read back from the store key the scope was made with.
#[cfg(feature = "panel-api")]
fn requests_scope_config(
    scope: &conn_api_client::store::ApiProjectScope,
) -> Option<conn_panel_service_proto::RequestsScopeConfig> {
    let rest = scope.key().strip_prefix("env/")?;
    let (len, rest) = rest.split_once('/')?;
    let len: usize = len.parse().ok()?;
    let environment = rest.get(..len)?.to_owned();
    let primary = conn_api_client::store::ApiProjectScope::new(&environment, &scope.project, true)
        .as_ref()
        == Some(scope);
    Some(conn_panel_service_proto::RequestsScopeConfig {
        environment,
        project: scope.project.clone(),
        primary,
    })
}

/// The owner's MCP context for the session. Unresolved ownership binds no editor; a linked
/// environment's project must carry that environment's prefix; only a primary project thread
/// binds its folder (`folder_bound`).
fn mcp_context(
    context: &WebPanelContext,
    scope: &super::web_bridge::McpEditorScope,
    linked: bool,
    owner_environment: Option<&str>,
) -> Option<conn_panel_service_proto::McpContextConfig> {
    use super::web_bridge::McpEditorScope;
    match scope {
        McpEditorScope::Unresolved => return None,
        McpEditorScope::Project(key) | McpEditorScope::Scratch(key)
            if linked
                && !owner_environment.is_some_and(|env| {
                    key.strip_prefix(env)
                        .is_some_and(|rest| rest.starts_with(':'))
                }) =>
        {
            return None;
        }
        _ => {}
    }
    let workspace_root = context
        .mcp
        .workspace_root
        .clone()
        .filter(|_| !linked && matches!(scope, McpEditorScope::Project(_)));
    Some(conn_panel_service_proto::McpContextConfig {
        owner_key: context.owner_key.clone(),
        environment_id: context.environment_id.clone(),
        thread_id: context.thread_id.clone(),
        project_id: context.project_id.clone(),
        folder_bound: workspace_root.is_some(),
        workspace_root: workspace_root.map(std::path::PathBuf::from),
        scope: scope.clone(),
        linked,
        owner_environment: owner_environment.map(str::to_owned),
    })
}

/// The toolbar's form of an observed `/api/send` response.
#[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
fn api_response(
    response: conn_panel_service_proto::ApiResponse,
) -> Option<conn_api_client::ApiResponse> {
    let mut value = serde_json::to_value(&response).ok()?;
    if let Some(object) = value.as_object_mut() {
        object.insert("body".into(), Value::String(response.body));
    }
    serde_json::from_value(value).ok()
}

/// Closes the page a recovered session recorded, when it still lives in that host process.
fn close_recorded_page(
    incarnation: conn_panel_service_proto::CefHostIncarnation,
    page: u64,
    cx: &mut gpui_kit::App,
) {
    let incarnation = conn_web::ipc::ProcessIncarnation {
        pid: incarnation.pid,
        start_time_us: incarnation.start_time_us,
    };
    cx.background_executor()
        .spawn(async move {
            let _ = conn_web::host_runtime::HostRuntime::global()
                .close_page_for_incarnation(incarnation, conn_web_proto::PageId(page));
        })
        .detach();
}

impl Render for WebPanelHost {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let load_failure = self.render_load_failure(cx);
        #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
        if let (Some(toolbar), Some(area)) = (&self.laravel_toolbar, &self.toolbar_area) {
            let bar = toolbar
                .read(cx)
                .is_visible()
                .then(|| WebToolbar::element(toolbar, cx));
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
                        .children(load_failure)
                        .child(
                            gpui_kit::canvas(
                                move |bounds, _window, _cx| {
                                    area.set(Some(conn_web::Rect {
                                        x: f32::from(bounds.origin.x),
                                        y: f32::from(bounds.origin.y),
                                        width: f32::from(bounds.size.width),
                                        height: f32::from(bounds.size.height),
                                    }));
                                },
                                |_, (), _, _| {},
                            )
                            .absolute()
                            .inset_0(),
                        ),
                )
                .children(bar)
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

#[cfg(test)]
#[path = "web_panel_session_tests.rs"]
mod session_tests;
pub use network_policy::{PanelNetworkPolicy, PanelRequestKind};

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
                identity: Default::default(),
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
                identity: Default::default(),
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
                    identity: Default::default(),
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
            Some("#1a1e21"),
            "dark-ocean panel background matches the card in the lab"
        );
        assert_eq!(
            vars.get("--radius").and_then(Value::as_str),
            Some("0.5rem"),
            "radius matches Conn default"
        );

        let Some(light_theme) = conn_theme::theme_by_id("conn-light") else {
            panic!("conn-light built-in theme must exist");
        };
        let light_payload = theme_payload(&Tokens::derive(&light_theme));
        assert_eq!(
            light_payload.get("appearance").and_then(Value::as_str),
            Some("light"),
            "light theme maps to light appearance"
        );
    }

    /// Reads a colour of the payload back.
    fn sent(payload: &Value, name: &str) -> Rgba {
        let value = payload["vars"][name].as_str().unwrap_or_default();
        conn_theme::parse_color(value).unwrap_or_else(|error| panic!("{name}: {error}"))
    }

    /// Reduce Transparency's tokens: the shell's fills without their alpha.
    fn opaque(mut tokens: Tokens) -> Tokens {
        tokens.shell_fill = tokens.shell_fill.with_alpha(1.0);
        tokens.shell_inner_fill = tokens.shell_card;
        tokens
    }

    #[test]
    fn theme_payload_background_is_the_cards_own_colour_in_every_theme() {
        for theme in conn_theme::builtin_themes() {
            let tokens = Tokens::derive(&theme);
            let card = conn_ui::chrome::card_solid_fill(&tokens);
            assert_eq!(
                theme_payload(&tokens)["vars"]["--background"],
                json!(rgba_to_css(card)),
                "{}",
                theme.id
            );
        }
    }

    /// A card that is the theme's own opaque colour is sent as it is, and so is every other colour,
    /// but where a theme's red is too faint for text. The red that is sent there changes its tint,
    /// so what stands on that may follow, in light only the ring: each still has on the page what it
    /// had, or more.
    #[test]
    fn theme_payload_of_an_opaque_card_is_the_themes_own_colours() {
        use conn_ui::color::{TEXT_CONTRAST, contrast};
        let light = conn_theme::theme_by_id("conn-light").expect("a built-in theme");
        let themes = conn_theme::builtin_themes();
        let reduced = themes
            .iter()
            .map(|theme| (theme.id.as_str(), opaque(Tokens::derive(theme))));
        let mut follow = Vec::new();
        for (id, tokens) in reduced.chain([("conn-light", Tokens::derive(&light))]) {
            let payload = theme_payload(&tokens);
            println!("reduced {id} {payload}");
            let page = tokens.shell_card;
            assert_eq!(payload["vars"]["--background"], json!(rgba_to_css(page)));
            let faint_red = contrast(tokens.destructive, page) < TEXT_CONTRAST;
            let dark = tokens.appearance == Appearance::Dark;
            if faint_red && dark {
                follow.push(id);
            }
            for (name, own, floor) in [
                ("--foreground", tokens.foreground, TEXT_CONTRAST),
                ("--muted-foreground", tokens.muted_foreground, TEXT_CONTRAST),
                ("--muted", tokens.muted, 1.0),
                ("--border", tokens.border, 1.0),
                ("--ring", tokens.ring, 1.0),
                ("--shell-control", tokens.shell_control, 1.0),
                ("--shell-divider", tokens.shell_divider, 1.0),
            ] {
                let same = payload["vars"][name] == json!(rgba_to_css(own));
                if !faint_red || !(dark || name == "--ring") {
                    assert!(same, "{id} {name}: {}", payload["vars"][name]);
                }
                let was = contrast(own, page);
                let is = contrast(sent(&payload, name), page);
                assert!(
                    same || is >= was.max(floor),
                    "{id} {name}: {was:.3} -> {is:.3}"
                );
            }
            // Nothing that stands on red, or on what does, uses these: they are the theme's own.
            let before = payload_before(&tokens);
            for name in [
                "--muted",
                "--card",
                "--card-foreground",
                "--secondary",
                "--secondary-foreground",
                "--accent",
                "--accent-foreground",
                "--code-background",
                "--shell-field",
                "--shell-control",
                "--radius",
                "--control-radius",
            ] {
                assert_eq!(payload["vars"][name], before["vars"][name], "{id} {name}");
            }
            // A theme whose red is text already is sent as it was, every value of it.
            if !faint_red {
                for (name, own) in before["vars"].as_object().expect("the variables") {
                    assert_eq!(&payload["vars"][name], own, "{id} {name}");
                }
            }
            // What was not checked for equality before is held to its contrast in every theme.
            for (name, own) in [
                ("--destructive", tokens.destructive),
                ("--destructive-foreground", tokens.destructive_foreground),
                ("--success-foreground", tokens.success_foreground),
                ("--warning-foreground", tokens.warning_foreground),
                ("--info-foreground", tokens.info_foreground),
            ] {
                let was = contrast(own, page).max(TEXT_CONTRAST);
                let is = contrast(sent(&payload, name), page);
                assert!(is >= was, "{id} {name}: {was:.3} -> {is:.3}");
            }
        }
        assert_eq!(
            follow,
            [
                "chat-dark",
                "grove-dark",
                "ocean-dark",
                "ember-dark",
                "iris-dark"
            ]
        );
    }

    /// The box of a change breakdown in Linked items: its line against its own fill, and against
    /// the row around it, at rest and under the pointer. The line of a toolbar button is mixed from
    /// the same one, on the same fill.
    #[test]
    fn theme_payload_borders_keep_their_contrast_on_both_sides() {
        use conn_ui::{chrome::composite_over, color::contrast};
        let mut lost = Vec::new();
        for theme in conn_theme::builtin_themes() {
            let tokens = Tokens::derive(&theme);
            for (mode, tokens) in [("", tokens.clone()), (" reduced", opaque(tokens))] {
                let (before, now) = before_and_now(&tokens);
                let (row, share) = match tokens.appearance {
                    Appearance::Dark => (0.05, 0.921_35),
                    Appearance::Light => (0.03, 0.933_33),
                };
                let sides = |payload: &Value| {
                    let get = |name| sent(payload, name);
                    let (line, fill) = (get("--shell-divider"), get("--shell-control"));
                    let (page, text) = (get("--background"), get("--foreground"));
                    let hovered = composite_over(text.with_alpha(row), page);
                    let button = conn_theme::color_mix_oklab(line, share, text);
                    [
                        ("box line on its fill", contrast(line, fill)),
                        ("box line on a hovered row", contrast(line, hovered)),
                        ("box line on the page", contrast(line, page)),
                        ("button line on its fill", contrast(button, fill)),
                        ("button line on the page", contrast(button, page)),
                    ]
                };
                for ((what, was), (_, is)) in sides(&before).into_iter().zip(sides(&now)) {
                    println!("{}{mode} {what} {was:.4} -> {is:.4}", theme.id);
                    if is < was {
                        lost.push(format!("{}{mode} {what}: {was:.4} -> {is:.4}", theme.id));
                    }
                }
            }
        }
        assert!(lost.is_empty(), "{lost:#?}");
    }

    /// Text that panels write on the page, `--destructive` too: it is the count of deleted lines in
    /// the Pull requests inbox and in Linked items. Then what they draw on it: status glyphs, lines.
    #[test]
    fn theme_payload_text_and_lines_keep_their_contrast_in_every_theme() {
        use conn_ui::color::{TEXT_CONTRAST, contrast};
        let mut at_the_limit = Vec::new();
        let mut lost = Vec::new();
        for theme in conn_theme::builtin_themes() {
            let tokens = Tokens::derive(&theme);
            let payload = theme_payload(&tokens);
            println!("{} {payload}", theme.id);
            let page = sent(&payload, "--background");
            let text = [
                ("--foreground", tokens.foreground),
                ("--muted-foreground", tokens.muted_foreground),
                ("--destructive", tokens.destructive),
                ("--destructive-foreground", tokens.destructive_foreground),
                ("--success-foreground", tokens.success_foreground),
                ("--warning-foreground", tokens.warning_foreground),
                ("--info-foreground", tokens.info_foreground),
            ];
            let drawn = [
                ("--success", tokens.success),
                ("--warning", tokens.warning),
                ("--info", tokens.info),
                ("--border", tokens.border),
                ("--ring", tokens.ring),
                ("--shell-control", tokens.shell_control),
                ("--shell-divider", tokens.shell_divider),
            ];
            let most = contrast(Rgba::new(1.0, 1.0, 1.0, 1.0), page);
            let text = text.map(|(name, own)| (name, own, TEXT_CONTRAST));
            for (name, own, floor) in text
                .into_iter()
                .chain(drawn.map(|(name, own)| (name, own, 1.0)))
            {
                let before = contrast(own, tokens.shell_card);
                let now = contrast(sent(&payload, name), page);
                println!("{} {name} {before:.2} -> {now:.2}", theme.id);
                // Decided by the task's owner (30 Dec 2026): the page has the card's exact colour,
                // and text that not even white can give there what it had on the darker page is
                // sent as pure white. That is the main text of three themes, listed below.
                if tokens.appearance == Appearance::Dark && most < before {
                    at_the_limit.push(format!("{} {name}", theme.id));
                    assert_eq!(now, most, "{} {name}: less than white", theme.id);
                } else if now < before || now < floor {
                    lost.push(format!("{} {name}: {before:.2} -> {now:.2}", theme.id));
                }
            }
        }
        assert!(lost.is_empty(), "{lost:#?}");
        assert_eq!(
            at_the_limit,
            [
                "dark-mono --foreground",
                "dark-ocean --foreground",
                "iris-dark --foreground"
            ]
        );
    }

    /// The panels also lay washes over the page, a hovered or a chosen row, and write a status on a
    /// tint of its colour. Text and glyphs keep there what they had, too.
    #[test]
    fn theme_payload_text_keeps_its_contrast_on_rows_and_pills_in_every_theme() {
        use conn_ui::chrome::composite_over;
        use conn_ui::color::{contrast, stepped};
        let mut lost = Vec::new();
        let mut at_the_limit = Vec::new();
        for theme in conn_theme::builtin_themes() {
            let tokens = Tokens::derive(&theme);
            let payload = theme_payload(&tokens);
            let page = sent(&payload, "--background");
            let (wash, shares): (f32, &[f32]) = match tokens.appearance {
                Appearance::Dark => (1.0, &[0.05, 0.075]),
                Appearance::Light => (0.0, &[0.03, 0.05, 0.06, 0.09]),
            };
            let wash = Rgba::new(wash, wash, wash, 1.0);
            // The ink, what is under it now and what the theme has for that, and how much of it.
            let mut uses = Vec::new();
            for (ink, own) in [
                ("--foreground", tokens.foreground),
                ("--muted-foreground", tokens.muted_foreground),
                ("--destructive", tokens.destructive),
                ("--success", tokens.success),
                ("--warning", tokens.warning),
                ("--info", tokens.info),
            ] {
                uses.extend(shares.iter().map(|share| (ink, own, wash, wash, *share)));
            }
            for (ink, own, tint, own_tint) in [
                (
                    "--destructive-foreground",
                    tokens.destructive_foreground,
                    "--destructive",
                    tokens.destructive,
                ),
                (
                    "--success-foreground",
                    tokens.success_foreground,
                    "--success",
                    tokens.success,
                ),
                (
                    "--warning-foreground",
                    tokens.warning_foreground,
                    "--warning",
                    tokens.warning,
                ),
                (
                    "--info-foreground",
                    tokens.info_foreground,
                    "--info",
                    tokens.info,
                ),
            ] {
                uses.push((ink, own, sent(&payload, tint), own_tint, 0.14));
            }
            uses.push((
                "--muted-foreground",
                tokens.muted_foreground,
                sent(&payload, "--foreground"),
                tokens.foreground,
                0.07,
            ));
            // The API panel's notice in dark.
            if tokens.appearance == Appearance::Dark {
                let tint = sent(&payload, "--warning");
                uses.push(("--warning", tokens.warning, tint, tokens.warning, 0.12));
            }
            for (ink, own, tint, own_tint, share) in uses {
                let ground = |tint: Rgba, page| composite_over(tint.with_alpha(share), page);
                let before = contrast(own, ground(own_tint, stepped(tokens.shell_card)));
                let now = contrast(sent(&payload, ink), ground(tint, page));
                let most = contrast(Rgba::new(1.0, 1.0, 1.0, 1.0), ground(tint, page));
                let at = format!("{} {ink} on {share}", theme.id);
                if tokens.appearance == Appearance::Dark && most < before {
                    println!("{at}: {before:.2} -> {now:.2}, white");
                    assert_eq!(now, most, "{at}: less than white");
                    at_the_limit.push(at);
                } else if now < before {
                    lost.push(format!("{at}: {before:.2} -> {now:.2}"));
                }
            }
        }
        assert!(lost.is_empty(), "{lost:#?}");
        // The main text again, white where not even that is enough: the three themes the owner
        // decided on, and by a hair a chosen row of two more.
        assert_eq!(
            at_the_limit,
            [
                "dark-mono --foreground on 0.05",
                "dark-mono --foreground on 0.075",
                "dark-ocean --foreground on 0.05",
                "dark-ocean --foreground on 0.075",
                "chat-dark --foreground on 0.075",
                "ocean-dark --foreground on 0.075",
                "iris-dark --foreground on 0.05",
            ]
        );
    }

    /// The dialog that links a pull request, on `--popover`. Cancel loses its fill under the pointer
    /// for a highlight, inside its line. Link is 90% of `--primary` there, and with the keyboard on
    /// it the focus line is 70% of `--ring`, inside. All from the CSS that is sent.
    #[test]
    fn theme_payload_dialog_lines_keep_their_contrast_at_rest_and_under_the_pointer() {
        use conn_ui::chrome::composite_over;
        use conn_ui::color::{contrast, contrast_unrounded};
        let states = |payload: &Value, dark: bool| {
            let get = |name| sent(payload, name);
            let derived = payload["vars"]["--shell-divider-header"]
                .as_str()
                .is_none_or(|value| value.starts_with("color-mix"));
            let (mix, share) = if dark {
                (0.921_35, 0.08)
            } else {
                (0.933_33, 0.06)
            };
            let (line, highlight) = if derived {
                (
                    conn_theme::color_mix_oklab(get("--shell-divider"), mix, get("--foreground")),
                    get("--foreground").with_alpha(share),
                )
            } else {
                (get("--shell-divider-header"), get("--shell-highlight"))
            };
            let popover = get("--popover");
            let button = get("--primary");
            let hovered = composite_over(button.with_alpha(0.9), popover);
            let focus = |fill| composite_over(get("--ring").with_alpha(0.7), fill);
            let text = get("--primary-foreground");
            [
                ("Cancel, its line on its fill", line, get("--shell-control")),
                ("Cancel, its line on the dialog", line, popover),
                (
                    "Cancel hovered, its line on its fill",
                    line,
                    composite_over(highlight, popover),
                ),
                ("Link, its focus line", focus(button), button),
                ("Link hovered, its focus line", focus(hovered), hovered),
                ("Link, its text", text, button),
                ("Link hovered, its text", text, hovered),
            ]
        };
        let mut lost = Vec::new();
        for (id, tokens) in every_look() {
            let (before, now) = before_and_now(&tokens);
            let dark = tokens.appearance == Appearance::Dark;
            for ((what, ink, ground), (_, new_ink, new_ground)) in
                states(&before, dark).into_iter().zip(states(&now, dark))
            {
                let was = (contrast_unrounded(ink, ground), contrast(ink, ground));
                let is = (
                    contrast_unrounded(new_ink, new_ground),
                    contrast(new_ink, new_ground),
                );
                println!("dialog {id}: {what}: {:.4} -> {:.4}", was.1, is.1);
                // One 8-bit step of the fill is the most that any of them may be short.
                let away = if light(new_ink) > light(new_ground) {
                    -1.0
                } else {
                    1.0
                } / 255.0;
                let step = |c: f32| (c + away).clamp(0.0, 1.0);
                let near = Rgba::new(
                    step(new_ground.r),
                    step(new_ground.g),
                    step(new_ground.b),
                    1.0,
                );
                let step = is.1 < was.1 && contrast_unrounded(new_ink, near) < was.0;
                // In Dark Ocean both lines under the pointer have on a screen all that they had.
                let reported = id == "dark-ocean" && what.contains("hovered") && is.1 < was.1;
                if step || reported {
                    lost.push(format!("{id}: {what}: {was:?} -> {is:?}"));
                }
            }
        }
        assert!(lost.is_empty(), "{lost:#?}");
    }

    fn light(colour: Rgba) -> f32 {
        conn_ui::color::contrast_unrounded(colour, Rgba::new(0.0, 0.0, 0.0, 1.0))
    }

    /// Linked items lays a status pill on a hovered or focused row: 14% of the status' colour over
    /// the row's wash of the text colour, and a muted pill's 7% of that. The menu of a pull request
    /// asks again on 14% of red.
    #[test]
    fn theme_payload_pills_keep_their_contrast_on_a_hovered_row() {
        let mut lost = Vec::new();
        for theme in conn_theme::builtin_themes() {
            let (before, now) = before_and_now(&Tokens::derive(&theme));
            let row = match theme.appearance {
                Appearance::Dark => 0.05,
                Appearance::Light => 0.03,
            };
            for (ink, tint, share) in [
                ("--destructive-foreground", "--destructive", 0.14),
                ("--success-foreground", "--success", 0.14),
                ("--warning-foreground", "--warning", 0.14),
                ("--info-foreground", "--info", 0.14),
                ("--muted-foreground", "--foreground", 0.07),
            ] {
                let pill = [("--foreground", row), (tint, share)];
                let was = shown(&before, ink, "--background", &pill);
                let is = shown(&now, ink, "--background", &pill);
                println!("{} {ink} on a row's pill {was:.3} -> {is:.3}", theme.id);
                if is < was {
                    lost.push(format!("{} {ink}: {was:.3} -> {is:.3}", theme.id));
                }
            }
            let confirm = [("--destructive", 0.14)];
            let ink = "--destructive-foreground";
            let was = shown(&before, ink, "--popover", &confirm);
            let is = shown(&now, ink, "--popover", &confirm);
            if is < was {
                lost.push(format!("{} menu {ink}: {was:.3} -> {is:.3}", theme.id));
            }
        }
        assert!(lost.is_empty(), "{lost:#?}");
    }

    /// The count of a reaction the user added is main text on 14% of `--info`, on the page and in
    /// a thread's raised box.
    #[test]
    fn theme_payload_a_chosen_reaction_keeps_the_contrast_of_its_count() {
        let mut at_the_limit = Vec::new();
        for theme in conn_theme::builtin_themes() {
            let (before, now) = before_and_now(&Tokens::derive(&theme));
            let raised = match theme.appearance {
                Appearance::Dark => "--shell-field",
                Appearance::Light => "--card",
            };
            for ground in ["--background", raised] {
                let chosen = [("--info", 0.14)];
                let was = shown(&before, "--foreground", ground, &chosen);
                let is = shown(&now, "--foreground", ground, &chosen);
                println!("{} count on {ground} {was:.3} -> {is:.3}", theme.id);
                if is < was {
                    assert_eq!(now["vars"]["--foreground"], "#ffffff", "{}", theme.id);
                    at_the_limit.push(format!("{} {ground}", theme.id));
                }
            }
        }
        // No `--info` leaves the glyphs and the outline drawn in it their contrast and white text
        // its own there.
        assert_eq!(
            at_the_limit,
            ["dark-mono --background", "dark-ocean --background"]
        );
    }

    /// What a page got before it had the card's colour, and what it gets now.
    fn before_and_now(tokens: &Tokens) -> (Value, Value) {
        (payload_before(tokens), theme_payload(tokens))
    }

    /// The payload as it was before the page had the card's colour: every token as it is.
    fn payload_before(tokens: &Tokens) -> Value {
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

    /// The contrast of `ink` on `layers`, each a share of a colour, over `ground`: all of them
    /// composited as sent and only then rounded.
    fn shown(payload: &Value, ink: &str, ground: &str, layers: &[(&str, f32)]) -> f32 {
        let under = layers.iter().fold(sent(payload, ground), |under, layer| {
            let over = sent(payload, layer.0).with_alpha(layer.1);
            conn_ui::chrome::composite_over(over, under)
        });
        conn_ui::color::contrast(sent(payload, ink), under)
    }

    /// Every bundled theme, as it is and with Reduce Transparency.
    fn every_look() -> Vec<(String, Tokens)> {
        let mut looks = Vec::new();
        for theme in conn_theme::builtin_themes() {
            let tokens = Tokens::derive(&theme);
            looks.push((theme.id.clone(), tokens.clone()));
            looks.push((format!("{} reduced", theme.id), opaque(tokens)));
        }
        looks
    }

    /// The CSS that `web_panel_theme.test.mjs` and `web_panel_contrast.test.mjs` give real panels:
    /// for every look what was sent before the page had the card's colour, and what is sent now.
    /// Any other value than these is a change to look at. Write them anew with
    /// `CONN_WRITE_PANEL_THEMES=1`.
    #[test]
    fn theme_payloads_are_the_ones_the_browser_tests_render() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/fixtures/web-panel-themes.json");
        let mut lines = Vec::new();
        for (id, tokens) in every_look() {
            let (before, now) = before_and_now(&tokens);
            lines.push(format!(
                "  {:?}: {{\n    \"before\": {before},\n    \"now\": {now}\n  }}",
                id
            ));
        }
        let text = format!("{{\n{}\n}}\n", lines.join(",\n"));
        if std::env::var_os("CONN_WRITE_PANEL_THEMES").is_some() {
            std::fs::write(&path, &text).expect("the fixture is written");
        }
        let fixture = std::fs::read_to_string(&path).expect("the fixture");
        for (now, pinned) in text.lines().zip(fixture.lines()) {
            assert_eq!(now, pinned);
        }
        assert_eq!(text.lines().count(), fixture.lines().count());
    }

    /// The shapes the panels draw from what they get: a raised box and an input
    /// (`--shell-field`), a hovered and a selected row (white over the page).
    #[test]
    fn theme_payload_shapes_stay_visible_on_the_page_in_every_dark_theme() {
        use conn_ui::color::contrast;
        let white = Rgba::new(1.0, 1.0, 1.0, 1.0);
        for theme in conn_theme::builtin_themes() {
            if theme.appearance == Appearance::Light {
                continue;
            }
            let payload = theme_payload(&Tokens::derive(&theme));
            let page = sent(&payload, "--background");
            for (shape, fill) in [
                ("raised box or input", sent(&payload, "--shell-field")),
                ("hovered row", white.with_alpha(0.05)),
                ("selected row", white.with_alpha(0.075)),
            ] {
                let shown = contrast(fill, page);
                assert!(shown >= 1.1, "{} {shape}: {shown}", theme.id);
            }
        }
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

    fn js_runtime() -> Option<std::path::PathBuf> {
        let mut candidates: Vec<std::path::PathBuf> = vec!["node".into(), "bun".into()];
        if let Some(home) = std::env::var_os("HOME") {
            candidates.push(std::path::PathBuf::from(home).join(".cache/conn-gpui/bin/bun"));
        }
        candidates.into_iter().find(|bin| {
            std::process::Command::new(bin)
                .arg("--version")
                .output()
                .is_ok_and(|o| o.status.success())
        })
    }

    #[test]
    fn visibility_js_only_delivers_a_boolean_and_coalesces_before_bootstrap() {
        let show = build_visibility_js(true);
        let hide = build_visibility_js(false);
        for script in [&show, &hide] {
            assert!(
                !script.contains("://")
                    && !script.contains("token")
                    && !script.contains("synthetic-secret")
            );
        }
        let harness = format!(
            r#"
const assert = require("node:assert/strict");
const window = {{}};
function show() {{ {show} }}
function hide() {{ {hide} }}
hide();
const pending = window.__connPanelPending;
assert.deepEqual(pending, [{{type: "visibility", payload: false}}]);
const bridge = {{type: "bridge", payload: {{token: "synthetic-secret"}}}};
pending.push(bridge);
for (let i = 0; i < 50; i++) {{ hide(); show(); }}
assert.deepEqual(window.__connPanelPending, [bridge, {{type: "visibility", payload: true}}]);
window.__connPanel = {{}};
delete window.__connPanelPending;
for (let i = 0; i < 50; i++) {{ show(); hide(); }}
assert.equal(window.__connPanelPending, undefined);
window.__connPanelPending = [bridge];
window.__connPanel.setVisible = true;
hide();
const seen = [];
window.__connPanel.setVisible = function(p) {{ seen.push(p); }};
hide();
show();
assert.deepEqual(seen, [false, true]);
assert.deepEqual(window.__connPanelPending, [bridge]);
"#
        );
        let output =
            std::process::Command::new(js_runtime().expect("Node or Bun for the visibility test"))
                .arg("-e")
                .arg(harness)
                .output()
                .expect("run visibility JS");
        assert!(output.status.success(), "visibility JS contract failed");
    }

    #[test]
    fn webmcp_bootstrap_and_dispatch_js_runtime_semantics() {
        let Some(node) = js_runtime() else {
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

        let reannounce = build_webmcp_reannounce_js("__connWebMcpInvoke_test");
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

  // A reattached host asks for the catalog again through the secret key, with no load.
  const before = logs.filter((l) => l.includes("webmcp:tools_changed")).length;
  {reannounce}
  await Promise.resolve();
  await Promise.resolve();
  const again = logs.filter((l) => l.includes("webmcp:tools_changed"));
  assert(again.length === before + 1, "the catalog is reported again");
  assert(JSON.parse(again[again.length - 1].slice("__conn_webmcp_test:".length)).tools[0].name === "beta", "the same catalog");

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
            "orbit.retired".to_owned(),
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
                    "orbit.retired".to_owned(),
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
            identity: Default::default(),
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
            identity: Default::default(),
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
            identity: Default::default(),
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
                        identity: Default::default(),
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
        // The service starts the relay at that origin's endpoint.
        assert_eq!(
            super::super::web_bridge::nodes_endpoint_for("https://fleet-tools.example.test:8443")
                .as_deref(),
            Some("wss://fleet-tools.example.test:8443/__conn/nodes-v1")
        );

        // Unbridged, at a wrong (preview) origin, or without both route ids: no relay.
        for (why, addon) in [
            (
                "unbridged",
                nodes_profile_panel(None, &[], Some(31), Some(502)),
            ),
            (
                "older names only",
                nodes_profile_panel(None, &["orbit.retired"], Some(31), Some(502)),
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
        }

        // A local manifest never binds a route, even when one is set on it.
        let mut local = addon;
        local.synced = false;
        assert!(WebPanelConfig::for_addon(&local).orbit_route.is_none());
    }

    /// One panel names a route alike wherever it is served, never with credentials, and a route
    /// never leads off the panel's own origin and folder.
    #[test]
    fn a_route_is_shared_below_the_panels_own_address() {
        let bundled = "http://127.0.0.1:4100/panels/radar/index.html?bridge=http%3A%2F%2F127.0.0.1%3A4100&token=synthetic-marker";
        let hosted = "https://radar.test/";
        let at = "http://127.0.0.1:4100/panels/radar/runs?view=failed&token=synthetic-marker#top";
        let route = route_below(bundled, at).expect("a route");
        assert_eq!(route, "/runs?view=failed#top");
        assert_eq!(
            address_at(hosted, &route).as_deref(),
            Some("https://radar.test/runs?view=failed#top")
        );
        let back = address_at(bundled, &route).expect("an address");
        assert_eq!(route_below(bundled, &back).as_deref(), Some(route.as_str()));
        assert!(
            back.contains("token=synthetic-marker"),
            "this Mac's own bridge"
        );
        for off in [
            "https://other.test/runs",
            "http://127.0.0.1:4100/panels/api/",
        ] {
            assert_eq!(route_below(bundled, off), None, "{off}");
        }
        for route in ["/../api/", "/%2e%2e/api/", "//other.test/", "runs"] {
            let address = address_at(bundled, route);
            assert!(
                address.as_deref().is_none_or(|address| {
                    address.starts_with("http://127.0.0.1:4100/panels/radar/")
                }),
                "{route} led to another place"
            );
        }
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
    fn a_page_learns_the_configured_hub_with_its_bridge() {
        let hub = Some("https://hub.example.com");
        assert_eq!(
            bridge_payload("http://127.0.0.1:1", "tok", hub),
            json!({"url": "http://127.0.0.1:1", "token": "tok", "hubUrl": "https://hub.example.com"})
        );
        assert_eq!(
            bridge_payload("http://127.0.0.1:1", "tok", None),
            json!({"url": "http://127.0.0.1:1", "token": "tok"})
        );
        let local = "http://127.0.0.1:1/p?bridge=b&token=tok";
        let with_hub = with_hub_param(local.to_owned(), hub);
        assert_eq!(
            with_hub,
            format!("{local}&bridge_hub=https%3A%2F%2Fhub.example.com")
        );
        assert_eq!(public_panel_url(&with_hub), "http://127.0.0.1:1/p");
        assert_eq!(with_hub_param(local.to_owned(), None), local);
        let remote = "https://orbit-panel.test/";
        assert_eq!(with_hub_param(remote.to_owned(), hub), remote);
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

        let authorized_plan = ViewPlan {
            target_url: "https://orbit-panel.test/".to_owned(),
            attach_bridge_credentials: true,
            bridge_origin: Some("https://orbit-panel.test".to_owned()),
            bridge_url: Some("http://127.0.0.1:1".to_owned()),
            bridge_token: Some("tok".to_owned()),
            hub_url: Some("https://hub.example.com".to_owned()),
        };
        let Some(doc_start_js) =
            build_document_start_bridge_js("https://orbit-panel.test", &authorized_plan)
        else {
            panic!("authorized remote origin gets document-start bridge queue");
        };
        assert!(doc_start_js.starts_with(
            "if(window===window.top&&location.origin===\"https://orbit-panel.test\")"
        ));
        assert!(doc_start_js.contains("__connPanelPending"));
        assert!(doc_start_js.contains(r#""hubUrl":"https://hub.example.com""#));
        assert!(
            build_document_start_bridge_js("https://evil.example", &authorized_plan).is_none(),
            "cross-origin document must never receive document-start bridge credentials"
        );
        let unauthorized_plan = ViewPlan {
            attach_bridge_credentials: false,
            ..authorized_plan
        };
        assert!(
            build_document_start_bridge_js("https://orbit-panel.test", &unauthorized_plan)
                .is_none()
        );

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
                identity: Default::default(),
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
            identity: Default::default(),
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
            identity: Default::default(),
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
            identity: Default::default(),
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
                        identity: Default::default(),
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
            assert_eq!(policy.private_params, ["bridge", "token", "bridge_hub"]);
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
