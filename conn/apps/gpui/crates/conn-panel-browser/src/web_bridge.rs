//! What a web panel's bridge serves, as Commander describes it to the persistent panel service
//! (`conn-panel-service`), which runs the bridge itself: per-panel loopback HTTP with static
//! files, `/health`, `/api/send`, `/api/requests`, `/conn/*`, `/mcp` and the desktop Nodes relay.
//!
//! Commander no longer serves any of it in process; [`crate::web_panel::WebPanelHost`] turns
//! this configuration into a service session ([`crate::panel_session`]).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

/// The bridge switch: one capability grants the whole bridge (`/api/send`, the allowed Conn calls
/// and streams under `/conn/*`, host actions, `/mcp` and the Nodes relay).
pub const CAPABILITY_API_SEND: &str = "api.send";

/// The path of the desktop Nodes relay's WebSocket at a panel's mounted origin.
pub const NODES_PATH: &str = "/__conn/nodes-v1";

pub use conn_panel_service_proto::McpEditorScope;

/// Static directory registration for one web-panel add-on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StaticAddonRoot {
    /// Canonical root directory of the add-on on disk.
    pub root_dir: PathBuf,
    /// Validated relative path to the add-on's HTML entrypoint (e.g. `"dist/index.html"`).
    pub entry_rel_path: String,
}

/// The Nodes relay target a trusted panel registration binds: the origin the registration
/// mounts the panel at (the relay's WebSocket endpoint is this origin plus [`NODES_PATH`]) and
/// the Orbit Project and Instance route the row names. Set by the host from the registration,
/// never from the page or a request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodesTarget {
    pub origin: String,
    pub route: super::addons::OrbitRoute,
}

/// What one panel's bridge serves.
#[derive(Clone, Debug, Default)]
pub struct WebBridgeConfig {
    /// The desktop Nodes relay target, for a bridged registration that binds a route.
    pub nodes: Option<NodesTarget>,
    /// Registered add-on static roots keyed by add-on id.
    pub static_roots: HashMap<String, StaticAddonRoot>,
    /// The bridge switch (`{"api.send"}`) when granted, else empty.
    pub capabilities: HashSet<String>,
    /// The registered origin the panel is mounted at, when it is not the bridge's own loopback
    /// origin. It is the only `Origin` the bridge serves.
    pub allowed_origins: HashSet<String>,
    /// The saved-requests file this bridge may read and write, keyed by the panel's registration
    /// id. Set by the host for a panel that holds the bridge switch, never from a manifest.
    pub requests_store: Option<PathBuf>,
    /// The page origin allowed to call `/api/requests`; `None` means the bridge's own origin.
    pub requests_origin: Option<String>,
}

/// The Nodes relay's WebSocket endpoint for a registered `origin`: `wss://` for `https://`,
/// `ws://` for a loopback `http://` dev origin, then [`NODES_PATH`]. `None` unless `origin` is
/// exactly an origin (no path, query, fragment or credentials) a panel may be registered at.
#[must_use]
pub fn nodes_endpoint_for(origin: &str) -> Option<String> {
    if !super::addons::is_valid_panel_url(origin)
        || super::addons::origin_of_url(origin).as_deref() != Some(origin)
    {
        return None;
    }
    let (scheme, authority) = match origin.split_once("://")? {
        ("https", authority) => ("wss", authority),
        ("http", authority) => ("ws", authority),
        _ => return None,
    };
    Some(format!("{scheme}://{authority}{NODES_PATH}"))
}
