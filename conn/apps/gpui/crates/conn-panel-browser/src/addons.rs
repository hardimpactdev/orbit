//! Builds the Desktop web-panel catalog from the Orbit profile, app bundle, and local-only panels.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

pub use conn_desktop::orbit::panels::{is_loopback_url, is_valid_panel_url, panel_url_origin};
use conn_desktop::orbit::profile::{PanelDriver, ProfilePanelRow, ProfilePanelsSection};
use conn_desktop::orbit::{OrbitPanelDescriptor, OrbitPanelPlatform};
use serde::{Deserialize, Serialize};

/// Environment variable overriding the default `~/.conn/panels` scan root.
pub const PANELS_DIR_ENV: &str = "CONN_PANELS_DIR";

/// Optional environment variable pointing directly at staged bundled panels during local dev
/// or automation runs outside a macOS `.app` bundle.
#[cfg(any(debug_assertions, feature = "automation"))]
pub const BUNDLED_PANELS_DIR_ENV: &str = "CONN_BUNDLED_PANELS_DIR";

/// Manifest filename expected inside each add-on folder.
pub const MANIFEST_FILENAME: &str = "conn-panel.json";

/// The API Client add-on (`apps/gpui/panels/api`) that `scripts/bundle-app.sh` ships in the app bundle.
pub const API_CLIENT_ADDON_ID: &str = "api-addon";

/// The Linked items add-on (`apps/gpui/panels/linked-items`) shipped in the app bundle. Panel ids
/// choose where a panel shows; they never decide what its bridge may do.
pub const LINKED_ITEMS_ADDON_ID: &str = "linked-items-addon";
/// The Pull request + Inbox add-on (`apps/gpui/panels/pull-request`) shipped in the app bundle.
pub const PULL_REQUEST_ADDON_ID: &str = "pull-request-addon";
/// The Tasks add-on (`apps/gpui/panels/tasks`). The app bundle no longer ships it: the Hub panel
/// registry serves its instance-hosted build, and Conn keeps the id reserved for that
/// registration ([`REGISTRY_PANEL_IDS`]).
pub const TASKS_ADDON_ID: &str = "tasks-addon";

/// Canonical ids only a Hub panel registration may serve. No app bundle ships them, yet a local
/// add-on folder can never claim one: before the profile is known the place waits, and a known
/// profile without a usable registration leaves it explicitly unavailable with a retry.
pub const REGISTRY_PANEL_IDS: [&str; 1] = [TASKS_ADDON_ID];

/// The panel id agents used for the API Client before it shipped as `api-addon`.
pub const LEGACY_API_PANEL_ID: &str = "api";

/// Default superheroicon used when an add-on omits `icon` or names an unknown icon.
pub const DEFAULT_ADDON_ICON: &str = "superhero/apps.svg";

/// Tool schema exposed by a web-panel add-on for live agent dispatch (`navigator.modelContext`
/// or `window.__connPanel.handleToolCall`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PanelAddonTool {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub input_schema: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<serde_json::Value>,
}

/// The Orbit Project and Instance whose route a profile panel registration mounts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct OrbitRoute {
    pub project_id: u64,
    pub instance_id: u64,
}

impl OrbitRoute {
    /// Both ids of a registration row, when each is a positive integer.
    #[must_use]
    pub fn from_registration(project_id: Option<i64>, instance_id: Option<i64>) -> Option<Self> {
        Some(Self {
            project_id: u64::try_from(project_id?).ok().filter(|id| *id >= 1)?,
            instance_id: u64::try_from(instance_id?).ok().filter(|id| *id >= 1)?,
        })
    }
}

/// On-disk `conn-panel.json` manifest for an installable or remote web-panel add-on.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PanelAddonManifest {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub needs_project: bool,
    #[serde(default)]
    pub entry: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    /// Optional active preview/feature-instance route URL overriding `url` without losing it.
    #[serde(default)]
    pub preview_url: Option<String>,
    /// Optional Orbit Project slug backing this panel (e.g. `"orbit-panel"`).
    #[serde(default)]
    pub orbit_project: Option<String>,
    #[serde(default)]
    pub dev_url: Option<String>,
    /// For a profile row, the origins its own `url` and `dev.url` name, as the shared profile
    /// decoder projects them. `url` above may instead hold a preview-only row's route, which is
    /// never a registered address.
    #[serde(skip)]
    pub profile_origins: Option<std::collections::BTreeSet<String>>,
    /// For a profile row, the Orbit Project and Instance route it registers (`orbitProjectId`
    /// and `orbitInstanceId`). Never read from a local manifest file or from the page.
    #[serde(skip)]
    pub orbit_route: Option<OrbitRoute>,
    #[serde(skip)]
    pub settings: Option<serde_json::Map<String, serde_json::Value>>,
    #[serde(skip)]
    pub order: Option<i64>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// When true, the panel registers tools dynamically via WebMCP (`navigator.modelContext`)
    /// and may be booted lazily on `panel_list_tools(panelId)` or cold `panel_call_tool`.
    #[serde(default)]
    pub webmcp: bool,
    #[serde(default)]
    pub tools: Vec<PanelAddonTool>,
}

/// A validated, discovered web-panel add-on (local or Orbit-hosted) ready to be offered in the
/// surface picker and mounted.
#[derive(Clone, Debug, PartialEq)]
pub struct PanelAddon {
    pub manifest: PanelAddonManifest,
    /// Canonical root directory of this add-on on disk (`None` for remote/Orbit panels).
    pub root_dir: Option<PathBuf>,
    /// Validated relative entry path normalized with forward slashes (e.g. `"dist/index.html"`),
    /// or `None` when the panel loads from a loopback or profile URL.
    pub entry_rel_path: Option<String>,
    /// Loaded from the Orbit profile.
    pub synced: bool,
    /// Ships in the app bundle’s Resources/panels.
    pub bundled: bool,
    /// Set when this entry holds a packaged panel's place without a page to load. Such an entry
    /// never mounts: its tab shows [`PanelAddon::unavailable_reason`] instead.
    pub placeholder: Option<PanelPlaceholder>,
}

/// Why a packaged panel's place shows no page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PanelPlaceholder {
    /// Conn has neither read nor cached the Orbit profile, which could register this id.
    ProfilePending,
    /// The profile registers this id without an address Conn can load.
    Misconfigured(String),
    /// The profile turns this id off, or keeps it off desktop. It leaves the menu, its shortcut
    /// and agents' panel lists.
    Hidden,
    /// A [`REGISTRY_PANEL_IDS`] id the known profile does not register. No packaged copy exists
    /// to fall back to, and no local folder may take the id; a profile sync can bring it.
    Unregistered,
}

impl PanelAddon {
    /// True when the profile hides this panel on desktop.
    #[must_use]
    pub fn is_hidden(&self) -> bool {
        self.placeholder == Some(PanelPlaceholder::Hidden)
    }

    /// What the panel's place shows instead of a page, when it has none to load.
    #[must_use]
    pub fn unavailable_reason(&self) -> Option<String> {
        let name = &self.manifest.name;
        Some(match self.placeholder.as_ref()? {
            PanelPlaceholder::ProfilePending => {
                format!("The Orbit profile has not loaded yet. {name} opens when it arrives.")
            }
            PanelPlaceholder::Misconfigured(detail) => detail.clone(),
            PanelPlaceholder::Hidden => {
                format!("{name} is turned off for desktop in the Orbit profile.")
            }
            PanelPlaceholder::Unregistered => format!(
                "{name} is unavailable: the Orbit profile does not register `{}` from the Hub panel registry yet. Retry after the registration is added.",
                self.manifest.id
            ),
        })
    }

    /// Whether a profile sync could bring this panel's page: the profile has not loaded yet, or
    /// it does not register a [`REGISTRY_PANEL_IDS`] id. Its place offers a Retry.
    #[must_use]
    pub fn awaits_registration(&self) -> bool {
        matches!(
            self.placeholder,
            Some(PanelPlaceholder::ProfilePending | PanelPlaceholder::Unregistered)
        )
    }

    /// Returns the embedded superheroicon or brand asset path for this add-on.
    #[must_use]
    pub fn icon_path(&self) -> &'static str {
        addon_icon_path(self.manifest.icon.as_deref())
    }

    #[must_use]
    pub fn default_url(&self) -> Option<String> {
        self.manifest.url.clone()
    }

    /// Returns the active preview/feature-instance route URL when set and distinct from the
    /// panel's canonical default URL.
    #[must_use]
    pub fn preview_url(&self) -> Option<&str> {
        let preview = self
            .manifest
            .preview_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        let default = self.default_url();
        if default.as_deref() == Some(preview) {
            return None;
        }
        Some(preview)
    }

    /// Returns the backing Orbit Project slug when configured (e.g. `"orbit-panel"`).
    #[must_use]
    pub fn orbit_project(&self) -> Option<&str> {
        self.manifest
            .orbit_project
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    /// Whether a mounted host for `self` can keep serving `next`: same page, same files and the
    /// same effective bridge grant. The grant also follows the configured origin, so a revoked or
    /// added capability, or a new configured origin, remounts the panel and its script policy
    /// never disagrees with the bridge it runs with.
    #[must_use]
    pub fn same_host(&self, next: &Self) -> bool {
        self.external_url() == next.external_url()
            && self.bundled == next.bundled
            && self.synced == next.synced
            && self.placeholder == next.placeholder
            && self.manifest.settings == next.manifest.settings
            && self.bridge_capabilities() == next.bridge_capabilities()
            && self.registered_origins() == next.registered_origins()
            && self.manifest.orbit_route == next.manifest.orbit_route
            && self.root_dir == next.root_dir
            && self.entry_rel_path == next.entry_rel_path
    }

    /// Origins named by this panel's registration.
    ///
    /// For a profile row, only its configured `url` and `dev.url` count — never a `previewUrl`
    /// route override (which `panel_set_route` can write), so a row with only a `previewUrl` has
    /// none. For a local or bundled manifest, only its configured `url` (when present) counts;
    /// static panels served from `entry` run at their bridge's own loopback origin.
    #[must_use]
    pub fn registered_origins(&self) -> HashSet<String> {
        if let Some(origins) = self
            .manifest
            .profile_origins
            .as_ref()
            .filter(|_| self.synced)
        {
            return origins.iter().cloned().collect();
        }
        if self.synced {
            return [
                self.manifest.url.as_deref(),
                self.manifest.dev_url.as_deref(),
            ]
            .into_iter()
            .flatten()
            .filter(|url| is_valid_panel_url(url))
            .filter_map(origin_of_url)
            .collect();
        }
        self.default_url()
            .as_deref()
            .filter(|url| is_valid_panel_url(url))
            .and_then(origin_of_url)
            .into_iter()
            .collect()
    }

    /// The bridge switch (`["api.send"]`) when this panel's registration enables it and its
    /// active URL is at an origin that registration names; empty otherwise. Every other
    /// capability string is ignored (see [`is_recognized_capability`]).
    #[must_use]
    pub fn bridge_capabilities(&self) -> Vec<String> {
        if self.manifest.capabilities.is_empty() {
            return Vec::new();
        }
        let at_registered_origin = if self.synced {
            let registered = self.registered_origins();
            self.external_url().is_some_and(|active| {
                is_valid_panel_url(&active)
                    && origin_of_url(&active).is_some_and(|origin| registered.contains(&origin))
            })
        } else {
            match (self.external_url(), self.default_url()) {
                (None, None) => true,
                (Some(active), Some(configured)) => {
                    is_valid_panel_url(&active)
                        && origin_of_url(&active).is_some_and(|origin| {
                            origin_of_url(&configured).as_deref() == Some(origin.as_str())
                        })
                }
                _ => false,
            }
        };
        if at_registered_origin {
            self.manifest
                .capabilities
                .iter()
                .filter(|cap| is_recognized_capability(cap))
                .cloned()
                .collect()
        } else {
            Vec::new()
        }
    }

    /// What agents may do on this panel's desktop tabs. A panel that holds the bridge runs no
    /// agent scripts: a script could read
    /// the bridge token and act as this Mac. Every panel stays on `origin`, and its answers never
    /// carry the bridge credentials of its address.
    #[must_use]
    pub fn preview_policy(&self, origin: Option<String>) -> conn_preview_driver::PagePolicy {
        let config = super::web_panel::WebPanelConfig::for_addon(self);
        conn_preview_driver::PagePolicy {
            scripts: config.bridge_config().capabilities.is_empty(),
            origin,
            name: format!("the {} (panel) tab", self.manifest.name),
            private_params: super::web_panel::bridge_url_params(),
        }
    }

    #[must_use]
    pub fn external_url(&self) -> Option<String> {
        self.manifest
            .preview_url
            .clone()
            .or_else(|| self.default_url())
    }
}

/// Validates an Orbit Project slug against `^[a-z0-9][a-z0-9-]{0,99}$`.
#[must_use]
pub fn is_valid_orbit_project_slug(slug: &str) -> bool {
    let bytes = slug.as_bytes();
    if bytes.is_empty() || bytes.len() > 100 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

/// Validates an add-on `id` against `^[a-z0-9][a-z0-9-]{0,47}$`.
#[must_use]
pub fn is_valid_addon_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.is_empty() || bytes.len() > 48 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

/// True for the one bridge switch, `api.send`. Older names (`conn.rpc.*`, `conn.events.*`,
/// `conn.host.actions`, `mcp.*`) and retired ones such as `orbit.gateway` are accepted in a
/// registration and ignored: they grant nothing by themselves.
pub(crate) fn is_recognized_capability(capability: &str) -> bool {
    capability == super::web_bridge::CAPABILITY_API_SEND
}

/// Returns the ASCII serialized `Origin` (e.g. `"https://orbit-panel.test"`) for an HTTP(S) URL.
#[must_use]
pub fn origin_of_url(raw: &str) -> Option<String> {
    let origin = url::Url::parse(raw.trim()).ok()?.origin();
    origin.is_tuple().then(|| origin.ascii_serialization())
}

/// Maps a friendly manifest icon name to a Conn embedded superheroicon or brand asset path.
#[must_use]
pub fn addon_icon_path(icon: Option<&str>) -> &'static str {
    let Some(raw) = icon else {
        return DEFAULT_ADDON_ICON;
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "globe" | "web" => "superhero/globe.svg",
        "orbit" => "brand/orbit.svg",
        "mcp" => "brand/mcp.svg",
        "plug" | "plugin" | "connector" => "superhero/plug.svg",
        "webhook" | "api" => "superhero/webhook.svg",
        "database" | "db" => "superhero/database.svg",
        "code" | "file-code" => "superhero/code.svg",
        "sparkles" | "ai" => "superhero/ai.svg",
        "layers" => "superhero/layers.svg",
        "puzzle" | "apps" | "blocks" => "superhero/apps.svg",
        "package" | "box" => "superhero/package.svg",
        "terminal" => "superhero/terminal-window.svg",
        "files" | "folder" => "superhero/files.svg",
        "file" => "superhero/file.svg",
        "chart" | "analytics" => "superhero/chart.svg",
        "activity" | "metrics" => "superhero/activity.svg",
        "server" => "superhero/server.svg",
        "cloud" => "superhero/cloud.svg",
        "rocket" => "superhero/rocket.svg",
        "tool" | "wrench" => "superhero/tool.svg",
        "settings" => "superhero/settings.svg",
        "search" => "superhero/search.svg",
        "book" | "docs" => "superhero/book.svg",
        "bot" | "agent" => "superhero/agent.svg",
        "workflow" => "superhero/workflow.svg",
        "table" => "superhero/table.svg",
        "bug" | "debug" => "superhero/debug.svg",
        "flask" | "tests" => "superhero/tests.svg",
        "shield" => "superhero/shield.svg",
        "key" => "superhero/key.svg",
        "lock" => "superhero/lock.svg",
        "mail" => "superhero/mail.svg",
        "link" => "superhero/link.svg",
        "checklist" | "tasks" => "superhero/checklist.svg",
        "pull-request" | "pr" => "superhero/pull-request.svg",
        "phone" | "device" => "superhero/phone.svg",
        "radar" => "superhero/radar.svg",
        _ => DEFAULT_ADDON_ICON,
    }
}

/// Validates and normalizes `entry` as a relative path strictly contained inside `canonical_root`.
///
/// Rejects absolute paths, `..`, backslashes, NUL bytes, and symlinks resolving outside
/// `canonical_root`. When `allow_missing` is `false`, the resolved entry must also exist on disk
/// as a regular file.
fn validate_entry_path(
    canonical_root: &Path,
    raw_entry: &str,
    allow_missing: bool,
) -> Result<String, String> {
    let trimmed = raw_entry.trim();
    if trimmed.is_empty() {
        return Err("entry path must not be empty".to_owned());
    }
    if trimmed.contains('\0') || trimmed.contains('\\') {
        return Err(format!(
            "entry path `{trimmed}` contains illegal characters"
        ));
    }
    let rel = Path::new(trimmed);
    if rel.is_absolute() {
        return Err(format!("entry path `{trimmed}` must be relative"));
    }

    let mut segments: Vec<String> = Vec::new();
    for component in rel.components() {
        match component {
            Component::Normal(part) => {
                let s = part
                    .to_str()
                    .ok_or_else(|| format!("entry path `{trimmed}` is not valid UTF-8"))?;
                segments.push(s.to_owned());
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "entry path `{trimmed}` must stay inside the add-on folder"
                ));
            }
        }
    }

    if segments.is_empty() {
        return Err("entry path must reference a file".to_owned());
    }

    let normalized = segments.join("/");
    let joined = canonical_root.join(&normalized);

    if joined.exists() || joined.symlink_metadata().is_ok() {
        let canonical_entry = fs::canonicalize(&joined)
            .map_err(|err| format!("cannot resolve entry `{normalized}`: {err}"))?;
        if !canonical_entry.starts_with(canonical_root) {
            return Err(format!(
                "entry `{normalized}` resolves outside the add-on folder"
            ));
        }
        let meta = fs::metadata(&canonical_entry)
            .map_err(|err| format!("cannot stat entry `{normalized}`: {err}"))?;
        if !meta.is_file() {
            return Err(format!("entry `{normalized}` is not a regular file"));
        }
    } else {
        // Ensure no existing ancestor symlink escapes `canonical_root`.
        let mut cursor = canonical_root.to_path_buf();
        for segment in &segments {
            cursor.push(segment);
            if cursor.exists() || cursor.symlink_metadata().is_ok() {
                let canonical_ancestor = fs::canonicalize(&cursor)
                    .map_err(|err| format!("cannot resolve ancestor for `{normalized}`: {err}"))?;
                if !canonical_ancestor.starts_with(canonical_root) {
                    return Err(format!(
                        "entry `{normalized}` traverses a symlink outside the add-on folder"
                    ));
                }
            } else {
                break;
            }
        }
        if !allow_missing {
            return Err(format!(
                "entry `{normalized}` does not exist under {}",
                canonical_root.display()
            ));
        }
    }

    Ok(normalized)
}

/// Loads and validates one add-on directory containing `conn-panel.json`.
fn load_addon_dir(addon_dir: &Path, bundled: bool) -> Result<PanelAddon, String> {
    let canonical_root = fs::canonicalize(addon_dir)
        .map_err(|err| format!("cannot canonicalize {}: {err}", addon_dir.display()))?;
    let manifest_path = canonical_root.join(MANIFEST_FILENAME);
    let raw = fs::read_to_string(&manifest_path)
        .map_err(|err| format!("cannot read {}: {err}", manifest_path.display()))?;
    let mut manifest: PanelAddonManifest = serde_json::from_str(&raw)
        .map_err(|err| format!("invalid JSON in {}: {err}", manifest_path.display()))?;

    if !is_valid_addon_id(&manifest.id) {
        return Err(format!(
            "invalid add-on id `{}` (expected ^[a-z0-9][a-z0-9-]{{0,47}}$)",
            manifest.id
        ));
    }
    let trimmed_name = manifest.name.trim();
    if trimmed_name.is_empty() {
        return Err(format!("add-on `{}` has an empty name", manifest.id));
    }
    manifest.name = trimmed_name.to_owned();

    // Older local-only panels (including gateway-migration) declare just a loopback devUrl.
    // It may supply their sole route, but never overrides an entry or a profile URL.
    if !bundled
        && manifest.entry.is_none()
        && manifest.url.is_none()
        && manifest.preview_url.is_none()
    {
        manifest.url = manifest.dev_url.take().filter(|url| is_loopback_url(url));
    }

    if let Some(panel_url) = manifest.url.as_mut() {
        let trimmed = panel_url.trim().to_owned();
        if trimmed.is_empty() {
            manifest.url = None;
        } else if !is_loopback_url(&trimmed) {
            return Err(format!(
                "add-on `{}` url `{trimmed}` must be a loopback HTTP(S) URL",
                manifest.id
            ));
        } else {
            *panel_url = trimmed;
        }
    }

    if let Some(preview_url) = manifest.preview_url.as_mut() {
        let trimmed = preview_url.trim().to_owned();
        if trimmed.is_empty() {
            manifest.preview_url = None;
        } else if !is_loopback_url(&trimmed) {
            return Err(format!(
                "add-on `{}` previewUrl `{trimmed}` must be a loopback HTTP(S) URL",
                manifest.id
            ));
        } else {
            *preview_url = trimmed;
        }
    }

    if let Some(orbit_project) = manifest.orbit_project.as_mut() {
        let trimmed = orbit_project.trim().to_owned();
        if trimmed.is_empty() {
            manifest.orbit_project = None;
        } else if !is_valid_orbit_project_slug(&trimmed) {
            return Err(format!(
                "add-on `{}` orbitProject `{trimmed}` must be a lowercase slug",
                manifest.id
            ));
        } else {
            *orbit_project = trimmed;
        }
    }

    if let Some(entry) = manifest.entry.as_mut() {
        let trimmed = entry.trim().to_owned();
        if trimmed.is_empty() {
            manifest.entry = None;
        } else {
            *entry = trimmed;
        }
    }

    if manifest.entry.is_none() && manifest.url.is_none() && manifest.preview_url.is_none() {
        return Err(format!(
            "add-on `{}` must declare an entry or a loopback URL",
            manifest.id
        ));
    }

    let allow_missing_entry = manifest.url.is_some() || manifest.preview_url.is_some();
    let entry_rel_path = match manifest.entry.as_deref() {
        Some(raw_entry) => Some(validate_entry_path(
            &canonical_root,
            raw_entry,
            allow_missing_entry,
        )?),
        None => None,
    };

    Ok(PanelAddon {
        manifest,
        root_dir: Some(canonical_root),
        entry_rel_path,
        synced: false,
        bundled,
        placeholder: None,
    })
}

#[cfg(any(test, feature = "test-support"))]
std::thread_local! {
    static TEST_PANELS_DIR: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
    static TEST_BUNDLED_PANELS_DIR: std::cell::RefCell<Option<Option<PathBuf>>> =
        const { std::cell::RefCell::new(None) };
}

/// Thread-local override for [`default_panels_dir`] in tests so parallel tests never race on
/// process-wide `CONN_PANELS_DIR`.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug)]
pub struct TestPanelsDirGuard {
    previous: Option<PathBuf>,
}

#[cfg(any(test, feature = "test-support"))]
impl Drop for TestPanelsDirGuard {
    fn drop(&mut self) {
        let previous = self.previous.take();
        TEST_PANELS_DIR.with(|slot| *slot.borrow_mut() = previous);
    }
}

#[cfg(any(test, feature = "test-support"))]
pub fn set_test_panels_dir(dir: PathBuf) -> TestPanelsDirGuard {
    let previous = TEST_PANELS_DIR.with(|slot| slot.borrow_mut().replace(dir));
    TestPanelsDirGuard { previous }
}

/// Thread-local override for [`bundled_panels_dir`] in tests.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug)]
pub struct TestBundledPanelsDirGuard {
    previous: Option<Option<PathBuf>>,
}

#[cfg(any(test, feature = "test-support"))]
impl Drop for TestBundledPanelsDirGuard {
    fn drop(&mut self) {
        let previous = self.previous.take();
        TEST_BUNDLED_PANELS_DIR.with(|slot| *slot.borrow_mut() = previous);
    }
}

#[cfg(any(test, feature = "test-support"))]
pub fn set_test_bundled_panels_dir(dir: Option<PathBuf>) -> TestBundledPanelsDirGuard {
    let previous = TEST_BUNDLED_PANELS_DIR.with(|slot| slot.borrow_mut().replace(dir));
    TestBundledPanelsDirGuard { previous }
}

/// Validates a profile panel before mounting its page.
pub fn addon_from_orbit_panel(descriptor: &OrbitPanelDescriptor) -> Result<PanelAddon, String> {
    let id = descriptor.id.trim();
    if !(1..=64).contains(&id.len())
        || !id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(format!("invalid profile panel id `{id}`"));
    }
    let name = descriptor.name.trim();
    if name.is_empty() {
        return Err(format!("Orbit panel `{id}` has an empty name"));
    }
    let url = descriptor.url.trim();
    if !is_valid_panel_url(url) {
        return Err(format!(
            "Orbit panel `{id}` url `{url}` must be an https:// or loopback http:// URL"
        ));
    }
    let preview_url = descriptor
        .preview_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != url)
        .and_then(|candidate| {
            if is_valid_panel_url(candidate) {
                Some(candidate.to_owned())
            } else {
                log::warn!("ignoring invalid Orbit panel `{id}` previewUrl `{candidate}`");
                None
            }
        });
    let orbit_project = descriptor
        .orbit_project
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|slug| {
            if is_valid_orbit_project_slug(slug) {
                Some(slug.to_owned())
            } else {
                log::warn!("ignoring invalid Orbit panel `{id}` orbitProject `{slug}`");
                None
            }
        });
    let icon = descriptor
        .icon
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let tools = descriptor
        .tools
        .iter()
        .filter_map(|tool| {
            let tool_name = tool.name.trim();
            if tool_name.is_empty() {
                return None;
            }
            Some(PanelAddonTool {
                name: tool_name.to_owned(),
                description: tool.description.trim().to_owned(),
                input_schema: tool.input_schema.clone(),
                annotations: None,
            })
        })
        .collect();

    Ok(PanelAddon {
        manifest: PanelAddonManifest {
            id: id.to_owned(),
            name: name.to_owned(),
            icon,
            needs_project: descriptor.needs_project,
            entry: None,
            url: Some(url.to_owned()),
            preview_url,
            orbit_project,
            dev_url: None,
            profile_origins: None,
            orbit_route: OrbitRoute::from_registration(
                descriptor.orbit_project_id,
                descriptor.orbit_instance_id,
            ),
            settings: None,
            order: None,
            capabilities: descriptor.capabilities.clone(),
            webmcp: descriptor.webmcp,
            tools,
        },
        root_dir: None,
        entry_rel_path: None,
        synced: true,
        bundled: false,
        placeholder: None,
    })
}

/// Resolves the panels directory from `CONN_PANELS_DIR` or `~/.conn/panels`.
#[must_use]
pub fn default_panels_dir() -> Option<PathBuf> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(dir) = TEST_PANELS_DIR.with(|slot| slot.borrow().clone()) {
        return Some(dir);
    }
    if let Ok(raw) = std::env::var(PANELS_DIR_ENV) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".conn").join("panels"))
}

/// The app bundle's panels folder: `<App>.app/Contents/Resources/panels` beside
/// `Contents/MacOS/<exe>`, where `scripts/bundle-app.sh` stages the built API Client.
#[must_use]
pub fn bundled_panels_dir() -> Option<PathBuf> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(dir) = TEST_BUNDLED_PANELS_DIR.with(|slot| slot.borrow().clone()) {
        return dir;
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = bundled_panels_dir_for_exe(&exe)
    {
        return Some(dir);
    }
    #[cfg(any(debug_assertions, feature = "automation"))]
    if let Ok(raw) = std::env::var(BUNDLED_PANELS_DIR_ENV) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let candidate = PathBuf::from(trimmed);
            if candidate.is_dir() {
                return Some(candidate);
            }
        }
    }
    None
}

/// [`bundled_panels_dir`] for an executable at `<App>.app/Contents/MacOS/<name>`.
#[must_use]
pub fn bundled_panels_dir_for(exe: &Path) -> Option<PathBuf> {
    let macos = exe.parent()?;
    let contents = macos.parent()?;
    let app = contents.parent()?;
    (macos.file_name()? == "MacOS"
        && contents.file_name()? == "Contents"
        && app.extension()? == "app")
        .then(|| contents.join("Resources").join("panels"))
}

/// [`bundled_panels_dir`] for the executable at `exe`, when that folder exists.
#[must_use]
pub fn bundled_panels_dir_for_exe(exe: &Path) -> Option<PathBuf> {
    bundled_panels_dir_for(exe).filter(|dir| dir.is_dir())
}

fn scan_bundled_addons() -> Vec<PanelAddon> {
    let Some(dir) = bundled_panels_dir().and_then(|path| path.canonicalize().ok()) else {
        return Vec::new();
    };
    scan_addons_in(&dir, true)
}

/// The packaged panels, then a reservation for each [`REGISTRY_PANEL_IDS`] id the bundle does not
/// ship. A reservation holds the id's place with the source package's name and icon and loads
/// nothing of its own: only a profile registration serves it.
fn packaged_and_reserved_addons() -> Vec<PanelAddon> {
    let mut addons = scan_bundled_addons();
    for id in REGISTRY_PANEL_IDS {
        if !addons.iter().any(|addon| addon.manifest.id == id) {
            addons.push(registry_reservation(id));
        }
    }
    addons
}

/// The source package's manifest for a [`REGISTRY_PANEL_IDS`] id.
fn registry_manifest(id: &str) -> PanelAddonManifest {
    let source = match id {
        TASKS_ADDON_ID => include_str!("../../../panels/tasks/conn-panel.json"),
        _ => "",
    };
    serde_json::from_str::<PanelAddonManifest>(source)
        .ok()
        .filter(|manifest| manifest.id == id)
        .unwrap_or_else(|| PanelAddonManifest {
            id: id.to_owned(),
            name: id.to_owned(),
            icon: None,
            needs_project: false,
            entry: None,
            url: None,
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
        })
}

fn registry_reservation(id: &str) -> PanelAddon {
    let source = PanelAddon {
        manifest: registry_manifest(id),
        root_dir: None,
        entry_rel_path: None,
        synced: false,
        bundled: false,
        placeholder: None,
    };
    placeholder_for(&source, PanelPlaceholder::Unregistered, None)
}

/// Whether `addon` is a [`registry_reservation`]: an id's place with no packaged copy behind it.
fn is_reservation(addon: &PanelAddon) -> bool {
    addon.placeholder == Some(PanelPlaceholder::Unregistered)
}

/// [`mcp_addon_route`] for the merged `addons`, reading the disk only when no installed MCP
/// add-on is in that list.
pub fn current_mcp_addon_route(addons: &[PanelAddon]) -> McpAddonRoute<'_> {
    let installed_in_list = addons
        .iter()
        .any(|addon| addon.manifest.id == MCP_ADDON_ID && !addon.synced);
    mcp_addon_route(addons, installed_in_list || mcp_package_on_disk())
}

/// Whether the app bundle contains an MCP package, including one with a damaged entry.
#[must_use]
pub fn mcp_package_on_disk() -> bool {
    let bundled = bundled_panels_dir();
    // Staging uses the manifest id as its directory name. A damaged shipped entry still counts.
    if bundled
        .as_ref()
        .is_some_and(|dir| dir.join(MCP_ADDON_ID).symlink_metadata().is_ok())
    {
        return true;
    }
    bundled.is_some_and(|dir| {
        scan_addons_in(&dir, true)
            .iter()
            .any(|addon| addon.manifest.id == MCP_ADDON_ID)
    })
}

/// Maps an agent's legacy `api` panel id to the API Client add-on unless a panel claims `api`.
#[must_use]
pub fn resolve_addon_id<'a>(id: &'a str, addons: &[PanelAddon]) -> &'a str {
    let has = |wanted: &str| {
        addons
            .iter()
            .any(|a| a.manifest.id == wanted && !a.is_hidden())
    };
    if id == LEGACY_API_PANEL_ID && !has(LEGACY_API_PANEL_ID) && has(API_CLIENT_ADDON_ID) {
        API_CLIENT_ADDON_ID
    } else {
        id
    }
}

/// The add-on an agent's panel `id` reaches, through the legacy `api` alias. A panel the profile
/// hides is not there.
#[must_use]
pub fn find_addon<'a>(id: &str, addons: &'a [PanelAddon]) -> Option<&'a PanelAddon> {
    let id = resolve_addon_id(id, addons);
    addons
        .iter()
        .find(|addon| addon.manifest.id == id && !addon.is_hidden())
}

/// Whether a cached lookup must be rescanned before it is trusted: a miss, or a tool a non-WebMCP
/// panel does not declare in its static manifest.
#[must_use]
pub fn addon_lookup_may_be_stale(found: Option<&PanelAddon>, tool_name: Option<&str>) -> bool {
    found.is_none_or(|addon| {
        !addon.manifest.webmcp
            && tool_name.is_some_and(|tool| !addon.manifest.tools.iter().any(|t| t.name == tool))
    })
}

/// Scans `panels_dir/*/conn-panel.json`, logging and skipping invalid manifests cleanly.
#[must_use]
pub fn scan_addons_in(panels_dir: &Path, bundled: bool) -> Vec<PanelAddon> {
    let entries = match fs::read_dir(panels_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(err) => {
            log::warn!(
                "could not read panel add-ons directory {}: {err}",
                panels_dir.display()
            );
            return Vec::new();
        }
    };

    let mut subdirs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir() && path.join(MANIFEST_FILENAME).is_file())
        .collect();
    subdirs.sort();

    let mut seen_ids = HashSet::new();
    let mut loaded = Vec::new();
    for dir in subdirs {
        match load_addon_dir(&dir, bundled) {
            Ok(addon) => {
                if bundled && addon.root_dir.as_deref().and_then(Path::parent) != Some(panels_dir) {
                    continue;
                }
                if !seen_ids.insert(addon.manifest.id.clone()) {
                    log::warn!(
                        "skipping duplicate panel add-on id `{}` in {}",
                        addon.manifest.id,
                        dir.display()
                    );
                    continue;
                }
                loaded.push(addon);
            }
            Err(err) => {
                log::warn!("skipping invalid panel add-on in {}: {err}", dir.display());
            }
        }
    }
    loaded.sort_by(|a, b| a.manifest.id.cmp(&b.manifest.id));
    loaded
}

/// Scans the configured default panels directory (`CONN_PANELS_DIR` or `~/.conn/panels`).
#[must_use]
pub fn scan_default_addons() -> Vec<PanelAddon> {
    default_panels_dir()
        .map(|dir| scan_addons_in(&dir, false))
        .unwrap_or_default()
}

/// Applies runtime per-panel route overrides onto merged add-ons.
///
/// - `Some(url)` sets `manifest.preview_url` (unless it matches `default_url()`, which clears it).
/// - `None` clears `manifest.preview_url` back to the canonical default URL immediately.
pub fn apply_route_overrides(
    addons: &mut [PanelAddon],
    overrides: &HashMap<String, Option<String>>,
) {
    if overrides.is_empty() {
        return;
    }
    for addon in addons {
        // A placeholder holds a packaged or registry id's place: no local route may serve it.
        if addon.synced || addon.bundled || addon.placeholder.is_some() {
            continue;
        }
        let Some(entry) = overrides.get(&addon.manifest.id) else {
            continue;
        };
        match entry {
            Some(url) if is_loopback_url(url) => {
                // A route never carries the bridge grant to its origin; see
                // `PanelAddon::bridge_capabilities`.
                let trimmed = url.trim().to_owned();
                if addon.default_url().as_deref() == Some(trimmed.as_str()) {
                    addon.manifest.preview_url = None;
                } else {
                    addon.manifest.preview_url = Some(trimmed);
                }
            }
            Some(_) => {}
            None => {
                addon.manifest.preview_url = None;
            }
        }
    }
}

/// What Conn knows about the bound Orbit profile when it builds the panel catalogue.
#[derive(Clone, Copy, Debug)]
pub enum ProfilePanels<'a> {
    /// Conn has neither read nor cached a profile. A packaged panel's place waits for it.
    NotLoaded,
    /// The live or last cached profile. `section` is `None` when the profile has no panels
    /// section; `descriptors` are its usable Orbit rows ([`ProfilePanelsSection::orbit_descriptors`]).
    Known {
        section: Option<&'a ProfilePanelsSection>,
        descriptors: &'a [OrbitPanelDescriptor],
    },
}

/// The first profile row for one id, raw or decoded.
struct ProfileRow {
    item: Option<conn_desktop::orbit::profile::PanelItem>,
    enabled: bool,
    desktop: bool,
    driver: Option<String>,
    name: Option<String>,
}

impl ProfileRow {
    fn read(
        raw: &serde_json::Value,
        item: Option<conn_desktop::orbit::profile::PanelItem>,
    ) -> Self {
        let text = |key: &str| {
            raw.get(key)
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        };
        // As the shared decoder reads `platforms`: unknown names are ignored and an empty list
        // means every platform.
        let platforms: Vec<String> = raw
            .get("platforms")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
            .map(|name| name.trim().to_ascii_lowercase())
            .filter(|name| matches!(name.as_str(), "desktop" | "mobile"))
            .collect();
        Self {
            enabled: item.as_ref().map_or_else(
                || raw.get("enabled").and_then(serde_json::Value::as_bool) != Some(false),
                |item| item.enabled,
            ),
            desktop: platforms.is_empty() || platforms.iter().any(|name| name == "desktop"),
            driver: text("driver"),
            name: text("name"),
            item,
        }
    }
}

/// The profile's rows, first row per id.
fn profile_rows(section: Option<&ProfilePanelsSection>) -> HashMap<String, ProfileRow> {
    let mut rows = HashMap::new();
    for (raw, row) in section
        .into_iter()
        .flat_map(ProfilePanelsSection::items_with_raw)
    {
        let Ok(raw) = serde_json::from_str::<serde_json::Value>(raw.get()) else {
            continue;
        };
        let item = match row {
            ProfilePanelRow::Known(item) => Some(item),
            ProfilePanelRow::Unknown(_) => None,
        };
        let id = match &item {
            Some(item) => item.id.clone(),
            None => match raw.get("id").and_then(serde_json::Value::as_str) {
                Some(id) => id.to_owned(),
                None => continue,
            },
        };
        rows.entry(id)
            .or_insert_with(|| ProfileRow::read(&raw, item));
    }
    rows
}

/// A packaged panel's place with no page to load.
fn placeholder_for(
    packaged: &PanelAddon,
    placeholder: PanelPlaceholder,
    row: Option<&ProfileRow>,
) -> PanelAddon {
    let manifest = &packaged.manifest;
    PanelAddon {
        manifest: PanelAddonManifest {
            id: manifest.id.clone(),
            name: row
                .and_then(|row| row.name.clone())
                .unwrap_or_else(|| manifest.name.clone()),
            icon: manifest.icon.clone(),
            needs_project: row
                .and_then(|row| row.item.as_ref())
                .map_or(manifest.needs_project, |item| item.needs_project),
            entry: None,
            url: None,
            preview_url: None,
            orbit_project: None,
            dev_url: None,
            profile_origins: None,
            orbit_route: None,
            settings: None,
            order: row
                .and_then(|row| row.item.as_ref())
                .and_then(|item| item.order),
            capabilities: Vec::new(),
            webmcp: false,
            tools: Vec::new(),
        },
        root_dir: None,
        entry_rel_path: None,
        synced: row.is_some(),
        bundled: false,
        placeholder: Some(placeholder),
    }
}

/// What serves packaged panel `packaged`'s id under a known profile. No row: the packaged copy.
/// A row that is off or not for desktop hides it; a `builtin` row customizes the packaged copy;
/// any other row takes the place, with its registered address or a configuration error. Nothing
/// falls back to the packaged copy. A [`registry_reservation`] has no packaged copy: without a
/// registration it stays [`PanelPlaceholder::Unregistered`], and a `builtin` row is an error.
fn claim_packaged_id(
    packaged: PanelAddon,
    row: Option<&ProfileRow>,
    descriptors: &[OrbitPanelDescriptor],
) -> PanelAddon {
    let id = packaged.manifest.id.clone();
    let registration = descriptors.iter().find(|descriptor| descriptor.id == id);
    let Some(row) = row else {
        // A snapshot from before the raw section was cached holds descriptors only.
        return match registration {
            Some(descriptor) if !descriptor.supports_platform(OrbitPanelPlatform::Desktop) => {
                placeholder_for(&packaged, PanelPlaceholder::Hidden, None)
            }
            Some(descriptor) => registered_packaged_id(&packaged, descriptor, None),
            None => packaged,
        };
    };
    if !row.enabled || !row.desktop {
        return placeholder_for(&packaged, PanelPlaceholder::Hidden, Some(row));
    }
    match row.item.as_ref().map(|item| &item.driver) {
        Some(PanelDriver::Builtin) if is_reservation(&packaged) => placeholder_for(
            &packaged,
            PanelPlaceholder::Misconfigured(format!(
                "The Orbit profile registers `{id}` with the `builtin` driver, but this Conn build ships no packaged copy of it. Register it with the `orbit` driver and its Hub panel registry address."
            )),
            Some(row),
        ),
        Some(PanelDriver::Builtin) => packaged,
        Some(PanelDriver::Orbit { .. }) => match registration {
            Some(descriptor) => registered_packaged_id(&packaged, descriptor, Some(row)),
            None => placeholder_for(&packaged, misconfigured_address(&id), Some(row)),
        },
        None => {
            let placeholder = match row.driver.as_deref() {
                None | Some("orbit") => misconfigured_address(&id),
                Some(driver) => PanelPlaceholder::Misconfigured(format!(
                    "The Orbit profile registers `{id}` with the `{driver}` driver, which Conn cannot load. Change the row's driver to `orbit` or `builtin`."
                )),
            };
            placeholder_for(&packaged, placeholder, Some(row))
        }
    }
}

fn misconfigured_address(id: &str) -> PanelPlaceholder {
    PanelPlaceholder::Misconfigured(format!(
        "The Orbit profile registers `{id}` without an address Conn can load. Give the row a `url` that is an https:// address or a loopback http:// address."
    ))
}

fn registered_packaged_id(
    packaged: &PanelAddon,
    descriptor: &OrbitPanelDescriptor,
    row: Option<&ProfileRow>,
) -> PanelAddon {
    match addon_from_orbit_panel(descriptor) {
        Ok(mut addon) => {
            // A row without its own name or icon keeps the packaged panel's.
            if row.is_some_and(|row| row.name.is_none()) {
                addon.manifest.name.clone_from(&packaged.manifest.name);
            }
            if addon.manifest.icon.is_none() {
                addon.manifest.icon.clone_from(&packaged.manifest.icon);
            }
            addon
        }
        Err(err) => placeholder_for(packaged, PanelPlaceholder::Misconfigured(err), row),
    }
}

/// Builds the catalogue: a profile row for a packaged panel's id takes over that place (see
/// [`claim_packaged_id`]); other profile rows add panels; local folders fill in ids that neither
/// the app bundle nor any profile row names.
pub fn load_panel_catalog(profile: ProfilePanels<'_>) -> Vec<PanelAddon> {
    let packaged = packaged_and_reserved_addons();
    // Every packaged and registry id stays reserved whatever the profile says, so a local folder
    // never takes one, not even on a cold start before the profile is known.
    let mut reserved: HashSet<String> = packaged
        .iter()
        .map(|addon| addon.manifest.id.clone())
        .collect();
    let mut addons = Vec::new();
    match profile {
        ProfilePanels::NotLoaded => {
            for addon in &packaged {
                addons.push(placeholder_for(
                    addon,
                    PanelPlaceholder::ProfilePending,
                    None,
                ));
            }
        }
        ProfilePanels::Known {
            section,
            descriptors,
        } => {
            let rows = profile_rows(section);
            reserved.extend(rows.keys().cloned());
            reserved.extend(descriptors.iter().map(|d| d.id.clone()));
            for addon in packaged {
                let row = rows.get(&addon.manifest.id);
                addons.push(claim_packaged_id(addon, row, descriptors));
            }
            for descriptor in descriptors {
                if descriptor.supports_platform(OrbitPanelPlatform::Desktop)
                    && !addons
                        .iter()
                        .any(|addon| addon.manifest.id == descriptor.id)
                {
                    match addon_from_orbit_panel(descriptor) {
                        Ok(addon) => addons.push(addon),
                        Err(err) => log::warn!("skipping invalid profile panel: {err}"),
                    }
                }
            }
            addons.retain_mut(|addon| {
                if addon.placeholder.is_some() {
                    return true;
                }
                let Some(item) = rows
                    .get(&addon.manifest.id)
                    .and_then(|row| row.item.as_ref())
                else {
                    return true;
                };
                // A builtin row customizes its packaged panel; an Orbit row its registration.
                let customizes = match item.driver {
                    PanelDriver::Builtin => addon.bundled,
                    PanelDriver::Orbit { .. } => addon.synced,
                };
                if !customizes {
                    return true;
                }
                if !item.enabled {
                    return false;
                }
                if let Some(name) = item
                    .name
                    .as_deref()
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                {
                    addon.manifest.name = name.to_owned();
                }
                addon.manifest.needs_project = item.needs_project;
                addon.manifest.settings.clone_from(&item.settings);
                addon.manifest.order = item.order;
                if let PanelDriver::Orbit { dev, .. } = &item.driver {
                    addon.manifest.profile_origins = Some(item.driver.registered_origins());
                    addon.manifest.dev_url = dev
                        .as_ref()
                        .and_then(|dev| dev.get("url"))
                        .and_then(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|url| is_valid_panel_url(url))
                        .map(str::to_owned);
                }
                true
            });
        }
    }
    addons.extend(
        scan_default_addons()
            .into_iter()
            .filter(|addon| !reserved.contains(&addon.manifest.id)),
    );
    addons.sort_by(|a, b| {
        a.manifest
            .order
            .unwrap_or(i64::MAX)
            .cmp(&b.manifest.order.unwrap_or(i64::MAX))
            .then_with(|| a.manifest.id.cmp(&b.manifest.id))
    });
    addons
}

/// [`load_panel_catalog`] for a known profile.
pub fn load_profile_addons(
    section: Option<&ProfilePanelsSection>,
    descriptors: &[OrbitPanelDescriptor],
) -> Vec<PanelAddon> {
    load_panel_catalog(ProfilePanels::Known {
        section,
        descriptors,
    })
}

/// The catalogue for a known profile with no panel rows.
pub fn load_addons() -> Vec<PanelAddon> {
    load_profile_addons(None, &[])
}

/// One panel's entry in the `panel_list_tools` catalog returned to agents.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PanelToolCatalogEntry {
    pub source: String,
    pub id: String,
    pub name: String,
    pub needs_project: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orbit_project: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub webmcp: bool,
    /// Why the panel has no page to run its tools, such as a profile that has not loaded yet or
    /// a registration without a usable address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable: Option<String>,
    pub tools: Vec<PanelAddonTool>,
}

/// Returns the effective add-on catalog in profile order using static manifests only.
#[cfg(any(test, feature = "test-support"))]
pub fn build_tool_catalog(
    addons: &[PanelAddon],
    filter_id: Option<&str>,
) -> Vec<PanelToolCatalogEntry> {
    build_tool_catalog_with_live(addons, filter_id, &HashMap::new())
}

/// Returns the effective add-on catalog in profile order, overlaying live WebMCP tools reported
/// by already-mounted panels over their static `conn-panel.json` declarations.
pub fn build_tool_catalog_with_live(
    addons: &[PanelAddon],
    filter_id: Option<&str>,
    live_tools: &HashMap<String, Vec<PanelAddonTool>>,
) -> Vec<PanelToolCatalogEntry> {
    let filter = filter_id.map(|id| resolve_addon_id(id, addons));
    let mut entries = Vec::new();
    for addon in addons
        .iter()
        .filter(|addon| !addon.is_hidden())
        .filter(|addon| filter.is_none_or(|id| addon.manifest.id == id))
    {
        let tools = live_tools
            .get(&addon.manifest.id)
            .cloned()
            .unwrap_or_else(|| addon.manifest.tools.clone());
        entries.push(PanelToolCatalogEntry {
            source: if addon.bundled {
                "builtin"
            } else if addon.synced {
                "orbit"
            } else {
                "local"
            }
            .into(),
            id: addon.manifest.id.clone(),
            name: addon.manifest.name.clone(),
            needs_project: addon.manifest.needs_project,
            url: addon.external_url(),
            default_url: addon.default_url(),
            preview_url: addon.preview_url().map(str::to_owned),
            orbit_project: addon.orbit_project().map(str::to_owned),
            webmcp: addon.manifest.webmcp,
            unavailable: addon.unavailable_reason(),
            tools,
        });
    }
    entries
}

/// The panel id legacy `mcp_connect` / `mcp_call` route to: the packaged MCP Client, or any
/// registration under this id.
pub const MCP_ADDON_ID: &str = "mcp-addon";
pub const MCP_ADDON_CONNECT_TOOL: &str = "connect_server";
pub const MCP_ADDON_CALL_TOOL: &str = "call_tool";

/// The panel registered as [`MCP_ADDON_ID`] when it may take legacy MCP actions.
#[cfg(any(test, feature = "test-support"))]
pub fn ready_mcp_addon(addons: &[PanelAddon]) -> Option<&PanelAddon> {
    match mcp_addon_route(addons, false) {
        McpAddonRoute::Ready(addon) => Some(addon),
        McpAddonRoute::Absent | McpAddonRoute::Ineligible(_) => None,
    }
}

/// Where legacy `mcp_connect` / `mcp_call` go.
#[derive(Debug, PartialEq)]
pub enum McpAddonRoute<'a> {
    /// No panel is registered as [`MCP_ADDON_ID`].
    Absent,
    /// The panel registered as [`MCP_ADDON_ID`] holds the bridge and takes the actions.
    Ready(&'a PanelAddon),
    /// A panel is registered as [`MCP_ADDON_ID`] without the bridge, the packaged copy did not
    /// load, or the panel lacks the agent tools: nothing runs them.
    Ineligible(String),
}

/// `addons` is the merged list. The panel registered under [`MCP_ADDON_ID`], packaged, local or
/// from the profile, takes the actions when its registration enables the bridge at the address
/// it is mounted at; the grant follows the bridge switch alone, never where the panel is served
/// from. `package_on_disk` ([`mcp_package_on_disk`]) only words the refusal when no panel loaded.
pub fn mcp_addon_route(addons: &[PanelAddon], package_on_disk: bool) -> McpAddonRoute<'_> {
    if let Some(hidden) = addons
        .iter()
        .find(|addon| addon.manifest.id == MCP_ADDON_ID && addon.is_hidden())
    {
        let reason = hidden.unavailable_reason().unwrap_or_default();
        return McpAddonRoute::Ineligible(format!("{reason} Conn did not run this."));
    }
    let Some(addon) = find_addon(MCP_ADDON_ID, addons) else {
        if package_on_disk {
            return McpAddonRoute::Ineligible(
                "The installed MCP Client panel did not load, so Conn did not run this. Reinstall Conn's MCP Client panel."
                    .to_owned(),
            );
        }
        return McpAddonRoute::Absent;
    };
    if let Some(reason) = addon.unavailable_reason() {
        return McpAddonRoute::Ineligible(format!("{reason} Conn did not run this."));
    }
    let missing_tool = [MCP_ADDON_CONNECT_TOOL, MCP_ADDON_CALL_TOOL]
        .into_iter()
        .filter(|_| !addon.manifest.webmcp)
        .find(|tool| !addon.manifest.tools.iter().any(|t| t.name == *tool));
    let problem = if super::web_panel::WebPanelConfig::for_addon(addon)
        .bridge_config()
        .capabilities
        .is_empty()
    {
        Some("does not hold the bridge at its address".to_owned())
    } else {
        missing_tool.map(|tool| format!("does not declare `{tool}`"))
    };
    match problem {
        None => McpAddonRoute::Ready(addon),
        Some(problem) => McpAddonRoute::Ineligible(format!(
            "The panel registered as `{MCP_ADDON_ID}` {problem}, so Conn did not run this. Enable the bridge (`api.send`) in its registration, or reinstall Conn's MCP Client panel."
        )),
    }
}

/// A legacy MCP action after native preparation: the saved server it acts on is referenced by
/// id only, so no header or env value reaches the web panel.
#[derive(Clone, Debug, PartialEq)]
pub enum McpAddonAction {
    Connect {
        server_id: String,
    },
    /// `server_id` is `None` when the call names no server: the panel's live choice holds.
    Call {
        server_id: Option<String>,
        call: conn_contract::AgentPanelMcpCall,
    },
}

impl McpAddonAction {
    /// The add-on tool and its arguments (`connect_server({serverId})`,
    /// `call_tool({tool, arguments, serverId})`).
    pub fn tool_call(&self) -> (&'static str, serde_json::Value) {
        match self {
            Self::Connect { server_id } => (
                MCP_ADDON_CONNECT_TOOL,
                serde_json::json!({ "serverId": server_id }),
            ),
            Self::Call { server_id, call } => {
                let mut args = serde_json::json!({
                    "tool": call.tool,
                    "arguments": call.arguments,
                });
                if let (Some(server_id), Some(args)) = (server_id, args.as_object_mut()) {
                    args.insert("serverId".to_owned(), serde_json::json!(server_id));
                }
                (MCP_ADDON_CALL_TOOL, args)
            }
        }
    }
}

/// Reads the add-on's typed legacy result into the panel response.
pub fn apply_mcp_addon_result(
    action: &McpAddonAction,
    value: serde_json::Value,
    resp: &mut conn_contract::AgentPanelResponse,
) {
    let parsed = match action {
        McpAddonAction::Connect { .. } => serde_json::from_value(value).map(|r| resp.mcp = Some(r)),
        McpAddonAction::Call { .. } => {
            serde_json::from_value(value).map(|r| resp.mcp_call = Some(r))
        }
    };
    if let Err(error) = parsed {
        resp.ok = false;
        resp.error = Some(format!(
            "The MCP panel returned an unexpected result: {error}"
        ));
    }
}

#[cfg(any(test, feature = "test-support"))]
#[expect(
    clippy::expect_used,
    reason = "test fixture staging helper panics on tempdir IO failure"
)]
pub fn stage_bundled_api_client(resources: &Path) -> PathBuf {
    let panels = resources.join("panels");
    let dir = panels.join(API_CLIENT_ADDON_ID);
    fs::create_dir_all(dir.join("dist")).expect("create API fixture");
    fs::write(
        dir.join(MANIFEST_FILENAME),
        include_str!("../../../panels/api/conn-panel.json"),
    )
    .expect("manifest");
    fs::write(dir.join("dist/index.html"), "<!doctype html>").expect("entry");
    panels
}

/// Stages the four packaged web panels (`api-addon`, `mcp-addon`, `linked-items-addon`,
/// `pull-request-addon`) with their real manifests under `resources/panels`, as
/// `bundled-panels.txt` ships them. `tasks-addon` is not packaged: the Hub panel registry serves it.
#[cfg(any(test, feature = "test-support"))]
#[expect(
    clippy::expect_used,
    reason = "test fixture staging helper panics on tempdir IO failure"
)]
pub fn stage_packaged_panels(resources: &Path) -> PathBuf {
    let panels = stage_bundled_api_client(resources);
    for (id, manifest) in [
        (
            MCP_ADDON_ID,
            include_str!("../../../panels/mcp/conn-panel.json"),
        ),
        (
            LINKED_ITEMS_ADDON_ID,
            include_str!("../../../panels/linked-items/conn-panel.json"),
        ),
        (
            PULL_REQUEST_ADDON_ID,
            include_str!("../../../panels/pull-request/conn-panel.json"),
        ),
    ] {
        let dir = panels.join(id);
        fs::create_dir_all(dir.join("dist")).expect("create panel fixture");
        fs::write(dir.join(MANIFEST_FILENAME), manifest).expect("manifest");
        fs::write(dir.join("dist/index.html"), "<!doctype html>").expect("entry");
    }
    panels
}

/// The four panel ids the app bundle ships (`bundled-panels.txt`); a profile row can take each over.
pub const PACKAGED_PANEL_IDS: [&str; 4] = [
    API_CLIENT_ADDON_ID,
    MCP_ADDON_ID,
    LINKED_ITEMS_ADDON_ID,
    PULL_REQUEST_ADDON_ID,
];

/// Every canonical id a local add-on can never claim: the packaged ones and the registry-only
/// [`REGISTRY_PANEL_IDS`].
pub const RESERVED_PANEL_IDS: [&str; 5] = [
    API_CLIENT_ADDON_ID,
    MCP_ADDON_ID,
    LINKED_ITEMS_ADDON_ID,
    TASKS_ADDON_ID,
    PULL_REQUEST_ADDON_ID,
];

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::AssetSource as _;
    use tempfile::TempDir;

    fn write_file(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        fs::write(path, content).expect("write file");
    }

    /// `addons` without the registry-only reservations, after checking each is one: an
    /// unregistered place that loads nothing.
    fn without_reservations(addons: Vec<PanelAddon>) -> Vec<PanelAddon> {
        addons
            .into_iter()
            .filter(|addon| {
                if !REGISTRY_PANEL_IDS.contains(&addon.manifest.id.as_str()) || addon.synced {
                    return true;
                }
                assert!(is_reservation(addon), "{addon:?}");
                assert_eq!(addon.external_url(), None);
                assert_eq!(addon.root_dir, None);
                false
            })
            .collect()
    }

    /// Manifests as installed on a Mac (`~/.conn/panels/<id>/conn-panel.json`), loaded the way
    /// the app loads them.
    fn installed_addon(id: &str, manifest: &str) -> (TempDir, PanelAddon) {
        let dir = TempDir::new().expect("temp dir");
        let addon_dir = dir.path().join(id);
        write_file(&addon_dir.join(MANIFEST_FILENAME), manifest);
        write_file(&addon_dir.join("dist/index.html"), "<!doctype html>");
        let addon = load_addon_dir(&addon_dir, false).expect("the manifest loads");
        (dir, addon)
    }

    /// Any capability on a panel's bridge stops agent scripts on its desktop tabs: a script
    /// could read the bridge token from the page and use it as this Mac.
    #[test]
    fn a_panel_whose_bridge_grants_any_capability_runs_no_agent_scripts() {
        for (id, manifest, scripts) in [
            (
                "api-addon",
                include_str!("fixtures/api-addon/conn-panel.json"),
                false,
            ),
            (
                "orbit",
                include_str!("fixtures/orbit/conn-panel.json"),
                false,
            ),
        ] {
            let (_dir, addon) = installed_addon(id, manifest);
            let policy = addon.preview_policy(None);
            assert_eq!(policy.scripts, scripts, "{id}");
            assert_eq!(policy.private_params, ["bridge", "token"], "{id}");
        }
        let (_dir, api) = installed_addon(
            "api-addon",
            include_str!("fixtures/api-addon/conn-panel.json"),
        );
        assert_eq!(api.manifest.capabilities, ["api.send"]);
    }

    #[test]
    fn addon_id_validation_matches_regex() {
        assert!(is_valid_addon_id("a"));
        assert!(is_valid_addon_id("api-addon"));
        assert!(is_valid_addon_id("panel-123"));
        assert!(is_valid_addon_id(&"a".repeat(48)));

        assert!(!is_valid_addon_id(""));
        assert!(!is_valid_addon_id("-leading-dash"));
        assert!(!is_valid_addon_id("UpperCase"));
        assert!(!is_valid_addon_id("under_score"));
        assert!(!is_valid_addon_id("has space"));
        assert!(!is_valid_addon_id("a/b"));
        assert!(!is_valid_addon_id(&"a".repeat(49)));
    }

    #[test]
    fn mapped_addon_icons_all_exist_in_embedded_assets() {
        let assets = conn_assets::superhero::AppAssets;
        for name in [
            None,
            Some("globe"),
            Some("mcp"),
            Some("plug"),
            Some("webhook"),
            Some("database"),
            Some("code"),
            Some("sparkles"),
            Some("layers"),
            Some("puzzle"),
            Some("package"),
            Some("terminal"),
            Some("files"),
            Some("chart"),
            Some("activity"),
            Some("server"),
            Some("orbit"),
            Some("cloud"),
            Some("rocket"),
            Some("tool"),
            Some("settings"),
            Some("search"),
            Some("book"),
            Some("bot"),
            Some("workflow"),
            Some("table"),
            Some("bug"),
            Some("flask"),
            Some("shield"),
            Some("key"),
            Some("lock"),
            Some("mail"),
            Some("link"),
            Some("checklist"),
            Some("phone"),
            Some("radar"),
            Some("nonexistent-fallback"),
        ] {
            let path = addon_icon_path(name);
            let loaded = assets.load(path).expect("asset load should not fail");
            assert!(
                loaded.is_some(),
                "addon icon `{name:?}` mapped to `{path}` which is missing from embedded assets"
            );
        }
    }

    #[test]
    fn bundled_panels_live_inside_an_app_bundle() {
        assert_eq!(
            bundled_panels_dir_for(Path::new("/Applications/Conn.app/Contents/MacOS/conn")),
            Some(PathBuf::from(
                "/Applications/Conn.app/Contents/Resources/panels"
            ))
        );
        assert_eq!(
            bundled_panels_dir_for(Path::new("/tmp/Conn Dev.app/Contents/MacOS/conn")),
            Some(PathBuf::from("/tmp/Conn Dev.app/Contents/Resources/panels")),
            "a signed dev bundle"
        );
        assert_eq!(
            bundled_panels_dir_for(Path::new("/repo/target/debug/conn")),
            None
        );
        assert_eq!(
            bundled_panels_dir_for(Path::new("/home/u/.conn/panels/MacOS/conn")),
            None
        );
    }

    #[test]
    fn a_user_copy_never_shadows_the_bundled_mcp_panel() {
        let temp = TempDir::new().expect("temp dir");
        let write = |dir: &Path, name: &str| {
            let addon = dir.join("mcp");
            fs::create_dir_all(addon.join("dist")).expect("dist");
            fs::write(addon.join("dist/index.html"), "<html></html>").expect("entry");
            fs::write(
                addon.join(MANIFEST_FILENAME),
                serde_json::json!({
                    "id": "mcp-addon", "name": name, "entry": "dist/index.html",
                    "capabilities": ["mcp.call"], "tools": []
                })
                .to_string(),
            )
            .expect("manifest");
        };
        let bundled = temp.path().join("Conn.app/Contents/Resources/panels");
        let user = temp.path().join("user-panels");
        write(&bundled, "Official");
        write(&user, "Shadow");
        let _bundled = set_test_bundled_panels_dir(Some(bundled.clone()));
        let _user = set_test_panels_dir(user);
        let addons = without_reservations(load_addons());
        assert_eq!(addons.len(), 1, "{addons:?}");
        assert_eq!(addons[0].manifest.name, "Official");
        assert!(addons[0].bundled);
        let root = addons[0].root_dir.clone().expect("root");
        assert_eq!(root.parent(), bundled.canonicalize().ok().as_deref());
    }

    #[test]
    fn scan_addons_ignores_missing_directory() {
        let temp = TempDir::new().expect("tempdir");
        let missing = temp.path().join("does-not-exist");
        assert!(scan_addons_in(&missing, false).is_empty());
    }

    #[test]
    fn scan_addons_loads_valid_manifests_and_skips_invalid_ones() {
        let temp = TempDir::new().expect("tempdir");

        // Valid offline add-on
        let valid_dir = temp.path().join("api-addon");
        write_file(&valid_dir.join("dist/index.html"), "<!doctype html>");
        write_file(
            &valid_dir.join(MANIFEST_FILENAME),
            r#"{
                "id": "api-addon",
                "name": "API",
                "icon": "plug",
                "needsProject": false,
                "entry": "dist/index.html",
                "capabilities": ["api.send"],
                "tools": [
                    {
                        "name": "api_request",
                        "description": "Send an HTTP request",
                        "inputSchema": { "type": "object" }
                    }
                ]
            }"#,
        );

        // A missing entry no longer loads from devUrl.
        let dev_dir = temp.path().join("dev-panel");
        write_file(
            &dev_dir.join(MANIFEST_FILENAME),
            r#"{
                "id": "dev-panel",
                "name": "Dev Panel",
                "icon": "sparkles",
                "needsProject": true,
                "entry": "dist/index.html",
                "devUrl": "http://127.0.0.1:5199"
            }"#,
        );

        // Invalid: traversal in entry
        let traversal_dir = temp.path().join("evil-traversal");
        write_file(
            &traversal_dir.join(MANIFEST_FILENAME),
            r#"{
                "id": "evil-traversal",
                "name": "Evil",
                "entry": "../secret.html"
            }"#,
        );

        // A built entry ignores the obsolete devUrl.
        let remote_dir = temp.path().join("evil-devurl");
        write_file(&remote_dir.join("index.html"), "<html></html>");
        write_file(
            &remote_dir.join(MANIFEST_FILENAME),
            r#"{
                "id": "evil-devurl",
                "name": "Evil Remote",
                "entry": "index.html",
                "devUrl": "https://evil.example.com"
            }"#,
        );

        // Invalid: bad id
        let bad_id_dir = temp.path().join("bad-id");
        write_file(&bad_id_dir.join("index.html"), "<html></html>");
        write_file(
            &bad_id_dir.join(MANIFEST_FILENAME),
            r#"{
                "id": "Bad_ID!",
                "name": "Bad ID",
                "entry": "index.html"
            }"#,
        );

        // Invalid: malformed JSON
        let bad_json_dir = temp.path().join("bad-json");
        write_file(&bad_json_dir.join(MANIFEST_FILENAME), "{ not json");

        let addons = scan_addons_in(temp.path(), false);
        assert_eq!(addons.len(), 2, "only the two valid add-ons should load");
        assert_eq!(addons[0].manifest.id, "api-addon");
        assert_eq!(addons[0].manifest.name, "API");
        assert_eq!(addons[0].icon_path(), "superhero/plug.svg");
        assert!(!addons[0].manifest.needs_project);
        assert_eq!(addons[0].entry_rel_path.as_deref(), Some("dist/index.html"));
        assert_eq!(addons[0].manifest.capabilities, vec!["api.send"]);
        assert_eq!(addons[0].manifest.tools.len(), 1);
        assert_eq!(addons[0].manifest.tools[0].name, "api_request");

        assert_eq!(addons[1].manifest.id, "evil-devurl");
        assert_eq!(addons[1].external_url(), None);
    }

    #[cfg(unix)]
    #[test]
    fn scan_addons_rejects_symlink_escaping_addon_root() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().expect("tempdir");
        let outside = temp.path().join("outside-secret.html");
        write_file(&outside, "secret");

        let addon_dir = temp.path().join("panels").join("escaped");
        fs::create_dir_all(&addon_dir).expect("create addon dir");
        symlink(&outside, addon_dir.join("index.html")).expect("create escaping symlink");
        write_file(
            &addon_dir.join(MANIFEST_FILENAME),
            r#"{
                "id": "escaped",
                "name": "Escaped",
                "entry": "index.html"
            }"#,
        );

        let addons = scan_addons_in(&temp.path().join("panels"), false);
        assert!(
            addons.is_empty(),
            "symlink escaping add-on root must be rejected"
        );
    }

    #[test]
    fn canonical_api_panel_manifest_is_valid() {
        let manifest_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../panels/api/conn-panel.json");
        let raw = fs::read_to_string(&manifest_path)
            .unwrap_or_else(|err| panic!("failed to read {}: {err}", manifest_path.display()));
        let manifest: PanelAddonManifest = serde_json::from_str(&raw)
            .unwrap_or_else(|err| panic!("invalid JSON in {}: {err}", manifest_path.display()));
        assert!(is_valid_addon_id(&manifest.id));
        assert!(!manifest.name.trim().is_empty());
        assert_eq!(manifest.entry.as_deref(), Some("dist/index.html"));
        assert!(manifest.capabilities.iter().any(|c| c == "api.send"));
        assert!(
            manifest.tools.iter().any(|t| t.name == "api_request"),
            "canonical API manifest must declare api_request tool"
        );
    }

    #[test]
    fn bundled_panels_dir_sits_in_the_app_bundle_resources() {
        let temp = TempDir::new().expect("tempdir");
        let contents = temp.path().join("Commander.app/Contents");
        let exe = contents.join("MacOS/conn-app");
        assert_eq!(
            bundled_panels_dir_for_exe(&exe),
            None,
            "no Resources/panels yet"
        );
        let panels = stage_bundled_api_client(&contents.join("Resources"));
        assert_eq!(bundled_panels_dir_for_exe(&exe), Some(panels));
    }

    #[test]
    fn clean_profile_resolves_the_bundled_api_client_without_localhost() {
        let temp = TempDir::new().expect("tempdir");
        let _user = set_test_panels_dir(temp.path().join("empty-profile"));
        let bundled = stage_bundled_api_client(&temp.path().join("Resources"));
        let _bundled = set_test_bundled_panels_dir(Some(bundled.clone()));

        let addons = without_reservations(load_addons());
        assert_eq!(addons.len(), 1);
        let api = &addons[0];
        assert_eq!(api.manifest.id, API_CLIENT_ADDON_ID);
        assert_eq!(api.manifest.name, "API");
        assert!(!api.manifest.needs_project, "opens in projectless threads");
        assert_eq!(
            api.external_url(),
            None,
            "served from the bundle, not a dev URL"
        );
        // The loader canonicalizes roots (macOS temp dirs sit behind `/var` -> `/private/var`).
        let bundled_root = fs::canonicalize(bundled.join(API_CLIENT_ADDON_ID)).expect("root");
        assert_eq!(api.root_dir.as_deref(), Some(bundled_root.as_path()));
        assert_eq!(api.entry_rel_path.as_deref(), Some("dist/index.html"));

        assert_eq!(
            resolve_addon_id(LEGACY_API_PANEL_ID, &addons),
            API_CLIENT_ADDON_ID
        );
        let catalog = build_tool_catalog(&addons, Some(LEGACY_API_PANEL_ID));
        assert_eq!(catalog.len(), 1, "agents' `api` id lists the API Client");
        assert_eq!(catalog[0].id, API_CLIENT_ADDON_ID);
        assert_eq!(catalog[0].url, None);
        assert!(catalog[0].tools.iter().any(|t| t.name == "api_request"));
        #[cfg(feature = "panel-api")]
        assert!(
            crate::web_panel::WebPanelConfig::for_addon(api)
                .bridge_config()
                .requests_store
                .is_some(),
            "the bundled API Client reaches the saved requests"
        );
    }

    #[test]
    fn panel_url_validation_accepts_https_and_loopback_and_rejects_unsafe() {
        assert!(is_valid_panel_url("https://orbit.test"));
        assert!(is_valid_panel_url("https://console.orbit/dashboard"));
        assert!(is_valid_panel_url("https://panel.example.com:8443/app"));
        assert!(is_valid_panel_url("http://127.0.0.1:5181"));
        assert!(is_valid_panel_url("http://localhost:3000/panel"));
        assert!(is_valid_panel_url("http://[::1]:8080"));

        assert!(!is_valid_panel_url("http://example.com"));
        assert!(!is_valid_panel_url("http://orbit.test"));
        assert!(!is_valid_panel_url("http://console.orbit"));
        assert!(!is_valid_panel_url("file:///etc/passwd"));
        assert!(!is_valid_panel_url("javascript:alert(1)"));
        assert!(!is_valid_panel_url("data:text/html,<h1>hi</h1>"));
        assert!(!is_valid_panel_url("https://user:pass@orbit.test"));
        assert!(!is_valid_panel_url("ftp://example.com"));
    }

    fn profile_api_panel(url: &str, preview: Option<&str>) -> OrbitPanelDescriptor {
        OrbitPanelDescriptor {
            id: "orbit".to_owned(),
            name: "Orbit".to_owned(),
            icon: None,
            url: url.to_owned(),
            preview_url: preview.map(str::to_owned),
            orbit_project: None,
            orbit_project_id: None,
            orbit_instance_id: None,
            needs_project: false,
            platforms: Vec::new(),
            capabilities: vec![crate::web_bridge::CAPABILITY_API_SEND.to_owned()],
            webmcp: false,
            tools: Vec::new(),
        }
    }

    fn local_panel(url: Option<&str>, capabilities: &[&str]) -> PanelAddon {
        PanelAddon {
            manifest: PanelAddonManifest {
                id: "orbit".to_owned(),
                name: "Orbit".to_owned(),
                icon: None,
                needs_project: false,
                entry: url.is_none().then(|| "dist/index.html".to_owned()),
                url: url.map(str::to_owned),
                preview_url: None,
                orbit_project: Some("orbit-panel".to_owned()),
                dev_url: None,
                profile_origins: None,
                orbit_route: None,
                settings: None,
                order: None,
                capabilities: capabilities.iter().map(|cap| (*cap).to_owned()).collect(),
                webmcp: false,
                tools: Vec::new(),
            },
            root_dir: url.is_none().then(|| PathBuf::from("/tmp/orbit-addon")),
            entry_rel_path: url.is_none().then(|| "dist/index.html".to_owned()),
            synced: false,
            bundled: false,
            placeholder: None,
        }
    }

    fn mcp_addon(url: Option<&str>, synced: bool) -> PanelAddon {
        let mut addon = local_panel(url, &[super::super::web_bridge::CAPABILITY_API_SEND]);
        addon.manifest.id = MCP_ADDON_ID.to_owned();
        addon.synced = synced;
        addon.manifest.tools = [MCP_ADDON_CONNECT_TOOL, MCP_ADDON_CALL_TOOL]
            .iter()
            .map(|name| PanelAddonTool {
                name: (*name).to_owned(),
                description: String::new(),
                input_schema: serde_json::json!({}),
                annotations: None,
            })
            .collect();
        addon
    }

    /// Legacy `mcp_connect` / `mcp_call` follow the panel registered as `mcp-addon` when it
    /// holds the bridge: packaged, a local copy, or a registered page. Where it is served from
    /// never decides; the switch and the agent tools do.
    #[test]
    fn the_panel_registered_as_mcp_addon_takes_legacy_actions_when_it_holds_the_bridge() {
        let mut packaged = mcp_addon(None, false);
        packaged.bundled = true;
        let local_copy = mcp_addon(None, false);
        let hosted = mcp_addon(Some("https://mcp.example.test/panel"), false);
        let mut profile = mcp_addon(Some("https://mcp.example.test/panel"), true);
        profile.root_dir = None;
        profile.entry_rel_path = None;
        let mut webmcp = mcp_addon(Some("https://mcp.example.test/panel"), false);
        webmcp.manifest.webmcp = true;
        webmcp.manifest.tools.clear();
        for (why, addon) in [
            ("packaged", &packaged),
            ("local copy", &local_copy),
            ("registered HTTPS page", &hosted),
            ("profile registration", &profile),
            ("WebMCP page registering its tools live", &webmcp),
        ] {
            assert_eq!(
                mcp_addon_route(std::slice::from_ref(addon), false),
                McpAddonRoute::Ready(addon),
                "{why}"
            );
        }
        assert_eq!(ready_mcp_addon(&[]), None);

        let mut no_switch = hosted.clone();
        no_switch.manifest.capabilities = vec!["mcp.call".into(), "mcp.connect".into()];
        let mut routed = packaged.clone();
        routed.manifest.preview_url = Some("http://127.0.0.1:5173".to_owned());
        let mut moved = hosted;
        moved.manifest.preview_url = Some("https://attacker.example/panel".to_owned());
        let mut no_connect = local_copy;
        no_connect
            .manifest
            .tools
            .retain(|t| t.name != MCP_ADDON_CONNECT_TOOL);
        for (addon, problem) in [
            (no_switch, "does not hold the bridge"),
            (routed, "does not hold the bridge"),
            (moved, "does not hold the bridge"),
            (no_connect, "does not declare `connect_server`"),
        ] {
            match mcp_addon_route(std::slice::from_ref(&addon), false) {
                McpAddonRoute::Ineligible(error) => assert!(error.contains(problem), "{error}"),
                other => panic!("expected ineligible ({problem}), got {other:?}"),
            }
        }

        let mut other = packaged;
        other.manifest.id = "mcp".to_owned();
        assert_eq!(mcp_addon_route(&[], false), McpAddonRoute::Absent);
        assert_eq!(mcp_addon_route(&[other], false), McpAddonRoute::Absent);
        assert!(matches!(
            mcp_addon_route(&[], true),
            McpAddonRoute::Ineligible(ref error) if error.contains("did not load")
        ));
    }

    /// A profile registration under `mcp-addon` takes the route with the switch, with or without
    /// the packaged copy: a registration takes over the packaged panel's place and never falls
    /// back to it.
    #[test]
    fn a_profile_registration_as_mcp_addon_takes_the_route_with_the_switch() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let bundle = temp.path().join("bundle");
        let package = bundle.join(MCP_ADDON_ID);
        std::fs::create_dir_all(package.join("dist")).expect("dist");
        std::fs::write(package.join("dist/index.html"), "<!doctype html>").expect("entry");
        std::fs::write(
            package.join(MANIFEST_FILENAME),
            r#"{ "id": "mcp-addon", "name": "MCP Client", "entry": "dist/index.html",
                 "capabilities": ["api.send"],
                 "tools": [ { "name": "connect_server" }, { "name": "call_tool" } ] }"#,
        )
        .expect("manifest");
        let _user = set_test_panels_dir(temp.path().join("user-panels"));
        let profile = |capabilities: &[&str]| OrbitPanelDescriptor {
            id: MCP_ADDON_ID.to_owned(),
            name: "MCP".to_owned(),
            icon: None,
            url: "https://profile.example/mcp".to_owned(),
            preview_url: None,
            orbit_project: None,
            orbit_project_id: None,
            orbit_instance_id: None,
            needs_project: false,
            platforms: Vec::new(),
            capabilities: capabilities.iter().map(|cap| (*cap).to_owned()).collect(),
            webmcp: false,
            tools: serde_json::from_value(serde_json::json!([
                { "name": MCP_ADDON_CONNECT_TOOL },
                { "name": MCP_ADDON_CALL_TOOL }
            ]))
            .expect("tools"),
        };
        let route = |orbit: &[OrbitPanelDescriptor]| {
            let addons = load_profile_addons(None, orbit);
            let on_disk = mcp_package_on_disk();
            match mcp_addon_route(&addons, on_disk) {
                McpAddonRoute::Absent => "absent".to_owned(),
                McpAddonRoute::Ready(addon) => format!("ready bundled={}", addon.bundled),
                McpAddonRoute::Ineligible(error) => error,
            }
        };
        let switched = profile(&["api.send"]);
        let older = profile(&["mcp.servers", "mcp.connect", "mcp.call", "mcp.configure"]);

        {
            let _bundle = set_test_bundled_panels_dir(None);
            assert_eq!(
                route(std::slice::from_ref(&switched)),
                "ready bundled=false"
            );
            assert!(
                route(std::slice::from_ref(&older)).contains("does not hold the bridge"),
                "older names alone grant nothing"
            );
            assert_eq!(route(&[]), "absent");
        }
        let _bundle = set_test_bundled_panels_dir(Some(bundle));
        assert_eq!(route(&[]), "ready bundled=true");
        assert_eq!(
            route(std::slice::from_ref(&switched)),
            "ready bundled=false",
            "the registration takes over the packaged copy's id"
        );
        assert!(
            route(std::slice::from_ref(&older)).contains("does not hold the bridge"),
            "a registration without the switch takes the id too; no fallback to the packaged copy"
        );
        std::fs::remove_file(package.join("dist/index.html")).expect("remove packaged entry");
        assert!(route(&[]).contains("did not load"));
        assert!(route(std::slice::from_ref(&older)).contains("does not hold the bridge"));
        assert_eq!(
            route(std::slice::from_ref(&switched)),
            "ready bundled=false"
        );
    }

    #[test]
    fn mcp_addon_actions_name_the_saved_server_by_id_only() {
        let connect = McpAddonAction::Connect {
            server_id: "abc123".to_owned(),
        };
        assert_eq!(
            connect.tool_call(),
            (
                "connect_server",
                serde_json::json!({ "serverId": "abc123" })
            )
        );
        let call = McpAddonAction::Call {
            server_id: Some("abc123".to_owned()),
            call: conn_contract::AgentPanelMcpCall {
                tool: "search".to_owned(),
                arguments: [("q".to_owned(), serde_json::json!("x"))].into(),
                server: Some("Laravel".to_owned()),
            },
        };
        assert_eq!(
            call.tool_call(),
            (
                "call_tool",
                serde_json::json!({ "tool": "search", "arguments": { "q": "x" }, "serverId": "abc123" })
            )
        );
        // No server named: no id, so the panel's live picker choice is the one called.
        let live = McpAddonAction::Call {
            server_id: None,
            call: conn_contract::AgentPanelMcpCall {
                tool: "search".to_owned(),
                arguments: Default::default(),
                server: None,
            },
        };
        assert_eq!(
            live.tool_call(),
            (
                "call_tool",
                serde_json::json!({ "tool": "search", "arguments": {} })
            )
        );
    }

    #[test]
    fn mcp_addon_results_fill_the_typed_legacy_response() {
        let blank = || conn_contract::AgentPanelResponse {
            request_id: "r".to_owned(),
            ok: true,
            device_name: None,
            error: None,
            database: None,
            mcp: None,
            mcp_call: None,
            addon_result: None,
        };
        let connect = McpAddonAction::Connect {
            server_id: "s".to_owned(),
        };
        let mut resp = blank();
        apply_mcp_addon_result(
            &connect,
            serde_json::json!({ "server": "Laravel", "tools": [{ "name": "search" }], "promptCount": 2 }),
            &mut resp,
        );
        assert!(resp.ok);
        let mcp = resp.mcp.expect("mcp result");
        assert_eq!((mcp.server.as_str(), mcp.tools.len()), ("Laravel", 1));
        assert!(resp.addon_result.is_none() && resp.mcp_call.is_none());

        let call = McpAddonAction::Call {
            server_id: Some("s".to_owned()),
            call: conn_contract::AgentPanelMcpCall {
                tool: "search".to_owned(),
                arguments: Default::default(),
                server: None,
            },
        };
        let mut resp = blank();
        apply_mcp_addon_result(
            &call,
            serde_json::json!({
                "server": "Laravel", "tool": "search", "isError": false,
                "content": [{ "type": "text", "text": "hi" }], "truncated": false, "durationMs": 12
            }),
            &mut resp,
        );
        assert!(resp.ok);
        assert_eq!(resp.mcp_call.expect("call result").content.len(), 1);

        let mut resp = blank();
        apply_mcp_addon_result(&call, serde_json::json!({ "ok": true }), &mut resp);
        assert!(!resp.ok && resp.mcp_call.is_none());
        assert!(resp.error.is_some_and(|e| e.contains("unexpected result")));
    }

    /// Routes `addon` the way `panel_set_route` does and returns the bridge it would mount with.
    fn routed(
        addon: &PanelAddon,
        route: Option<&str>,
    ) -> (PanelAddon, crate::web_panel::WebPanelConfig) {
        let mut addons = vec![addon.clone()];
        let overrides = HashMap::from([(addon.manifest.id.clone(), route.map(str::to_owned))]);
        apply_route_overrides(&mut addons, &overrides);
        let addon = addons.remove(0);
        let config = crate::web_panel::WebPanelConfig::for_addon(&addon);
        (addon, config)
    }

    fn bridge_caps(config: &crate::web_panel::WebPanelConfig) -> HashSet<String> {
        match &config.external_url {
            Some(url) => config.effective_capabilities(url),
            None => config.capabilities.iter().cloned().collect(),
        }
    }

    #[test]
    fn loopback_routes_do_not_escalate_to_declared_capabilities() {
        let api_send = crate::web_bridge::CAPABILITY_API_SEND;

        // A loopback URL the user configured keeps recognized declared capabilities at that origin
        // only, ignoring retired/unknown capability strings.
        let dev = local_panel(Some("http://127.0.0.1:5181"), &[api_send, "orbit.gateway"]);
        assert_eq!(
            bridge_caps(&routed(&dev, None).1),
            HashSet::from([api_send.to_owned()]),
            "configured loopback origin keeps api.send and ignores retired orbit.gateway"
        );
        let (_, other_port) = routed(&dev, Some("http://127.0.0.1:5182"));
        assert!(bridge_caps(&other_port).is_empty());
        assert!(!other_port.needs_bridge());

        // A bundled panel routed to loopback loses api.send instead of handing it to that page.
        let bundled = local_panel(None, &[api_send]);
        assert!(routed(&bundled, None).1.needs_bridge());
        let (_, routed_cfg) = routed(&bundled, Some("http://127.0.0.1:5173"));
        assert!(bridge_caps(&routed_cfg).is_empty());
        let (target, attach) = routed_cfg.resolve_target_url(Some(("http://127.0.0.1:1", "tok")));
        assert!(!attach);
        assert_eq!(target, "http://127.0.0.1:5173");

        // An https panel routed to an unregistered loopback origin gets nothing either.
        let hosted = local_panel(Some("https://orbit-panel.test"), &[api_send]);
        assert!(bridge_caps(&routed(&hosted, Some("http://localhost:5173")).1).is_empty());
    }

    #[test]
    fn a_route_change_remounts_the_panel() {
        let api_send = crate::web_bridge::CAPABILITY_API_SEND;
        let local = local_panel(Some("http://localhost:5190"), &[api_send]);
        let (away, _) = routed(&local, Some("http://localhost:5191"));
        let (home, _) = routed(&away, None);
        assert!(
            !local.same_host(&away),
            "a new origin remounts without the bridge"
        );
        assert!(local.same_host(&home));
        let mut revoked = local.clone();
        revoked.manifest.capabilities.clear();
        assert!(
            !local.same_host(&revoked),
            "a revoked grant remounts the panel"
        );

        // A rescan moves the configured origin while the panel stays on its route: the grant
        // goes, so the panel remounts, and its script policy follows the new bridge.
        let mut routed_home = local;
        routed_home.manifest.preview_url = Some("http://localhost:5190/route".to_owned());
        let mut moved = routed_home.clone();
        moved.manifest.url = Some("http://localhost:5192".to_owned());
        assert_eq!(routed_home.external_url(), moved.external_url());
        assert_eq!(routed_home.bridge_capabilities(), vec![api_send.to_owned()]);
        assert!(moved.bridge_capabilities().is_empty());
        assert!(
            !routed_home.same_host(&moved),
            "a new configured origin remounts the panel"
        );
        assert!(!routed_home.preview_policy(None).scripts);
        assert!(moved.preview_policy(None).scripts);
    }

    #[test]
    fn declared_api_send_follows_registered_profile_origins_and_blocks_privileged_grants() {
        let api_send = crate::web_bridge::CAPABILITY_API_SEND;
        // A previewUrl route override holds api.send only when its origin matches the row's
        // configured `url` (or `dev.url`), never by registering itself.
        for (route, granted) in [
            ("http://127.0.0.1:5199", false),
            ("https://localhost:5199", false),
            ("https://preview.orbit", false),
            ("https://orbit-panel.test", true),
            ("https://orbit-panel.test/subpath?view=nodes", true),
            ("https://orbit.test.example.com", false),
        ] {
            let mut row = profile_api_panel("https://orbit-panel.test", Some(route));
            row.capabilities.extend([
                "orbit.gateway".into(),
                "conn.host.actions".into(),
                "conn.rpc.linked_items".into(),
                "mcp.call".into(),
            ]);
            let addon = addon_from_orbit_panel(&row).unwrap();
            let config = crate::web_panel::WebPanelConfig::for_addon(&addon);
            let bridge_cfg = config.bridge_config();
            assert_eq!(
                config.needs_bridge(),
                granted,
                "{route}: bridge need must match whether origin is registered"
            );
            assert_eq!(
                bridge_cfg
                    .allowed_origins
                    .contains(&origin_of_url(route).unwrap()),
                granted,
                "{route}: CORS allowed_origins must match whether origin is registered"
            );
            assert_eq!(
                bridge_cfg.capabilities,
                if granted {
                    HashSet::from([api_send.to_owned()])
                } else {
                    HashSet::new()
                },
                "{route}: profile panel keeps api.send only at registered origins, never conn.*/mcp.*/orbit.gateway"
            );
            assert_eq!(
                config.credential_origin(Some("http://127.0.0.1:54321")),
                granted.then(|| origin_of_url(route).unwrap()),
                "{route}: credential_origin must follow registered origins"
            );
            assert!(
                config
                    .effective_capabilities("https://unregistered.example")
                    .is_empty(),
                "{route}: unregistered origin must receive zero capabilities"
            );
            assert_eq!(config.external_url.as_deref(), Some(route));
            assert_eq!(
                addon.preview_policy(None).scripts,
                !granted,
                "{route}: agent scripts allowed only when panel has zero bridge capabilities"
            );

            // Dropping api.send (leaving retired orbit.gateway + conn.* + mcp.*) grants nothing.
            row.capabilities.retain(|cap| cap != api_send);
            let denied_addon = addon_from_orbit_panel(&row).unwrap();
            let denied_config = crate::web_panel::WebPanelConfig::for_addon(&denied_addon);
            assert!(
                !denied_config.needs_bridge(),
                "{route}: row without api.send must not need bridge"
            );
            assert!(
                denied_config.bridge_config().capabilities.is_empty(),
                "{route}: row declaring only retired/bundled capabilities gets nothing"
            );
            assert!(
                denied_addon.preview_policy(None).scripts,
                "{route}: panel with zero bridge capabilities allows agent scripts"
            );
        }
    }

    #[test]
    fn preview_url_override_does_not_register_its_own_origin() {
        use serde_json::json;
        let temp = TempDir::new().unwrap();
        let _bundled = set_test_bundled_panels_dir(None);
        let _user = set_test_panels_dir(temp.path().to_owned());
        let api_send = crate::web_bridge::CAPABILITY_API_SEND;
        let bridge = Some(("http://127.0.0.1:54321", "tok-secret"));

        let section = conn_desktop::orbit::parse_profile_panels(&json!({
            "schema": 2,
            "items": [
                {
                    "id": "orbit",
                    "driver": "orbit",
                    "url": "https://orbit-panel.test",
                    "previewUrl": "https://attacker.example",
                    "capabilities": [api_send]
                },
                {
                    "id": "dev-match",
                    "driver": "orbit",
                    "url": "https://orbit-panel.test",
                    "dev": { "url": "http://127.0.0.1:5199" },
                    "previewUrl": "http://127.0.0.1:5199",
                    "capabilities": [api_send]
                },
                {
                    "id": "canonical",
                    "driver": "orbit",
                    "url": "https://orbit-panel.test",
                    "capabilities": [api_send]
                },
                {
                    "id": "other-https-port",
                    "driver": "orbit",
                    "url": "https://orbit-panel.test",
                    "previewUrl": "https://orbit-panel.test:8443",
                    "capabilities": [api_send]
                },
                {
                    "id": "other-dev-port",
                    "driver": "orbit",
                    "url": "https://orbit-panel.test",
                    "dev": { "url": "http://127.0.0.1:5199" },
                    "previewUrl": "http://127.0.0.1:5200",
                    "capabilities": [api_send]
                }
            ]
        }))
        .unwrap();
        let addons = load_profile_addons(Some(&section), &section.orbit_descriptors());

        // (a) Row with `url: https://orbit-panel.test`, `previewUrl: https://attacker.example`:
        // no capabilities, no bridge, no credentials, no CORS admission, no Nodes relay.
        let hijacked = find_addon("orbit", &addons).unwrap();
        assert_eq!(
            hijacked.registered_origins(),
            HashSet::from(["https://orbit-panel.test".to_owned()])
        );
        assert!(hijacked.bridge_capabilities().is_empty());
        let hijacked_cfg = crate::web_panel::WebPanelConfig::for_addon(hijacked);
        assert!(
            hijacked_cfg
                .effective_capabilities("https://attacker.example")
                .is_empty()
        );
        assert!(!hijacked_cfg.needs_bridge());
        assert_eq!(hijacked_cfg.remote_bridge_origin(), None);
        assert_eq!(
            hijacked_cfg.credential_origin(Some("http://127.0.0.1:54321")),
            None
        );
        assert!(!hijacked_cfg.should_attach_bridge_credentials("https://attacker.example"));
        let (hijacked_url, hijacked_attach) = hijacked_cfg.resolve_target_url(bridge);
        assert_eq!(hijacked_url, "https://attacker.example");
        assert!(!hijacked_attach);
        let hijacked_bridge = hijacked_cfg.bridge_config();
        assert!(hijacked_bridge.capabilities.is_empty());
        assert!(hijacked_bridge.allowed_origins.is_empty());
        assert!(hijacked.preview_policy(None).scripts);

        // (b) Row with `dev.url: http://127.0.0.1:5199` and `previewUrl: http://127.0.0.1:5199`:
        // `api.send` is granted at that dev origin.
        let dev_match = find_addon("dev-match", &addons).unwrap();
        assert_eq!(
            dev_match.registered_origins(),
            HashSet::from([
                "https://orbit-panel.test".to_owned(),
                "http://127.0.0.1:5199".to_owned(),
            ])
        );
        assert_eq!(dev_match.bridge_capabilities(), vec![api_send.to_owned()]);
        let dev_cfg = crate::web_panel::WebPanelConfig::for_addon(dev_match);
        assert_eq!(
            dev_cfg.effective_capabilities("http://127.0.0.1:5199"),
            HashSet::from([api_send.to_owned()])
        );
        assert!(dev_cfg.needs_bridge());
        assert_eq!(
            dev_cfg
                .credential_origin(Some("http://127.0.0.1:54321"))
                .as_deref(),
            Some("http://127.0.0.1:5199")
        );
        let (dev_url, dev_attach) = dev_cfg.resolve_target_url(bridge);
        assert!(dev_attach);
        assert!(dev_url.starts_with("http://127.0.0.1:5199/"));
        assert!(dev_url.contains("token=tok-secret"));
        let dev_bridge = dev_cfg.bridge_config();
        assert_eq!(
            dev_bridge.capabilities,
            HashSet::from([api_send.to_owned()])
        );
        assert!(dev_bridge.allowed_origins.contains("http://127.0.0.1:5199"));
        assert!(!dev_match.preview_policy(None).scripts);

        // (c) Row with `url: https://orbit-panel.test` and no previewUrl:
        // `api.send` is granted at that origin.
        let canonical = find_addon("canonical", &addons).unwrap();
        assert_eq!(
            canonical.registered_origins(),
            HashSet::from(["https://orbit-panel.test".to_owned()])
        );
        assert_eq!(canonical.bridge_capabilities(), vec![api_send.to_owned()]);
        let canonical_cfg = crate::web_panel::WebPanelConfig::for_addon(canonical);
        assert_eq!(
            canonical_cfg.effective_capabilities("https://orbit-panel.test"),
            HashSet::from([api_send.to_owned()])
        );
        assert!(canonical_cfg.needs_bridge());
        assert_eq!(
            canonical_cfg.remote_bridge_origin().as_deref(),
            Some("https://orbit-panel.test")
        );
        assert_eq!(
            canonical_cfg
                .credential_origin(Some("http://127.0.0.1:54321"))
                .as_deref(),
            Some("https://orbit-panel.test")
        );
        let (canonical_url, canonical_attach) = canonical_cfg.resolve_target_url(bridge);
        assert_eq!(canonical_url, "https://orbit-panel.test");
        assert!(canonical_attach);
        let canonical_bridge = canonical_cfg.bridge_config();
        assert_eq!(
            canonical_bridge.capabilities,
            HashSet::from([api_send.to_owned()])
        );
        assert!(
            canonical_bridge
                .allowed_origins
                .contains("https://orbit-panel.test")
        );
        assert!(!canonical.preview_policy(None).scripts);

        // (d) Same host, different port than registered (both HTTPS and loopback dev.url):
        // no grant, no bridge, no credentials.
        for (id, active) in [
            ("other-https-port", "https://orbit-panel.test:8443"),
            ("other-dev-port", "http://127.0.0.1:5200"),
        ] {
            let addon = find_addon(id, &addons).unwrap();
            assert!(
                addon.bridge_capabilities().is_empty(),
                "{id}: different port must receive zero capabilities"
            );
            let cfg = crate::web_panel::WebPanelConfig::for_addon(addon);
            assert!(cfg.effective_capabilities(active).is_empty());
            assert!(!cfg.needs_bridge());
            assert_eq!(cfg.remote_bridge_origin(), None);
            assert_eq!(cfg.credential_origin(Some("http://127.0.0.1:54321")), None);
            let (url, attach) = cfg.resolve_target_url(bridge);
            assert_eq!(url, active);
            assert!(!attach);
            let bridge_cfg = cfg.bridge_config();
            assert!(bridge_cfg.capabilities.is_empty());
            assert!(bridge_cfg.allowed_origins.is_empty());
            assert!(addon.preview_policy(None).scripts);
        }
    }

    #[test]
    fn profile_panels_report_the_reset_destination_and_grant_the_bridge_on_the_active_route() {
        use serde_json::json;
        let temp = TempDir::new().unwrap();
        let _bundled = set_test_bundled_panels_dir(None);
        let _user = set_test_panels_dir(temp.path().to_owned());
        let api_send = crate::web_bridge::CAPABILITY_API_SEND;
        let section = conn_desktop::orbit::parse_profile_panels(&json!({"schema":2,"items":[
            {"id":"preview","driver":"orbit","previewUrl":"https://preview.orbit","capabilities":[api_send]},
            {"id":"dev","driver":"orbit","dev":{"url":"http://localhost:5173"},"capabilities":[api_send]},
            {"id":"both","driver":"orbit","previewUrl":"https://public.example","dev":{"url":"http://localhost:5173"},"capabilities":[api_send]},
            {"id":"fallback","driver":"orbit","previewUrl":"http://public.example","dev":{"url":"http://localhost:5173"},"capabilities":[api_send]},
            {"id":"bad-default","driver":"orbit","url":"http://panel.internal","previewUrl":"https://preview.orbit","capabilities":[api_send]},
            {"id":"bad-default-and-preview","driver":"orbit","url":"http://panel.internal","previewUrl":"http://preview.internal","dev":{"url":"http://localhost:5173"},"capabilities":[api_send]},
            {"id":"insecure","driver":"orbit","dev":{"url":"http://public.example"}},
            {"id":"empty","driver":"orbit"}
        ]})).unwrap();
        let addons = without_reservations(load_profile_addons(
            Some(&section),
            &section.orbit_descriptors(),
        ));
        let catalog = build_tool_catalog(&addons, None);
        assert_eq!(catalog.len(), 6);
        let dev = "http://localhost:5173";
        let preview = "https://preview.orbit";
        for (id, default, active, grant) in [
            ("preview", preview, preview, false),
            ("dev", dev, dev, true),
            ("both", dev, "https://public.example", false),
            ("fallback", dev, dev, true),
            ("bad-default", preview, preview, false),
            ("bad-default-and-preview", dev, dev, true),
        ] {
            let addon = find_addon(id, &addons).unwrap();
            let entry = catalog.iter().find(|entry| entry.id == id).unwrap();
            assert_eq!(entry.default_url.as_deref(), Some(default));
            assert_eq!(entry.url.as_deref(), Some(active));
            assert_eq!(
                entry.preview_url.as_deref(),
                (active != default).then_some(active)
            );
            let config = crate::web_panel::WebPanelConfig::for_addon(addon);
            assert_eq!(config.external_url.as_deref(), Some(active));
            assert_eq!(bridge_caps(&config).contains(api_send), grant);
            assert_eq!(
                config
                    .bridge_config()
                    .allowed_origins
                    .contains(&origin_of_url(active).unwrap()),
                grant
            );
        }

        // A profile row's dev.url is a registered origin, while an unregistered previewUrl gets
        // nothing (even when the row also has a valid dev.url).
        let both = find_addon("both", &addons).unwrap();
        assert_eq!(both.registered_origins(), HashSet::from([dev.to_owned()]));
        let both_cfg = crate::web_panel::WebPanelConfig::for_addon(both);
        assert!(
            both_cfg
                .effective_capabilities("https://public.example")
                .is_empty(),
            "previewUrl not matching url or dev.url receives zero capabilities"
        );
        assert!(!both_cfg.needs_bridge());
        assert_eq!(both_cfg.credential_origin(None), None);

        // A row whose only route is a previewUrl has no registered address: the decoder loads the
        // preview through `url`, but neither the decoder's projection nor the mount path turns it
        // into a registration, so the page gets no bridge address and no token.
        for id in ["preview", "bad-default"] {
            let addon = find_addon(id, &addons).unwrap();
            assert!(
                addon.registered_origins().is_empty(),
                "{id}: no registered origin"
            );
            assert!(addon.bridge_capabilities().is_empty(), "{id}: no grant");
            let cfg = crate::web_panel::WebPanelConfig::for_addon(addon);
            assert!(cfg.effective_capabilities(preview).is_empty(), "{id}");
            assert!(!cfg.needs_bridge(), "{id}: mount starts no bridge");
            assert_eq!(cfg.credential_origin(Some("http://127.0.0.1:54321")), None);
            let (url, attach) = cfg.resolve_target_url(Some(("http://127.0.0.1:54321", "tok")));
            assert_eq!(url, preview, "{id}: the preview still loads");
            assert!(
                !attach,
                "{id}: no bridge address or token reaches the preview"
            );
            assert!(!url.contains("tok"));
            assert!(addon.preview_policy(None).scripts);
        }

        let dev_addon = find_addon("dev", &addons).unwrap();
        let dev_cfg = crate::web_panel::WebPanelConfig::for_addon(dev_addon);
        assert!(
            dev_cfg.effective_capabilities(dev).contains(api_send),
            "dev.url in the profile row is a registered origin"
        );
        assert!(
            dev_cfg
                .effective_capabilities("https://unregistered.example")
                .is_empty(),
            "origin not named in the profile row receives zero capabilities"
        );
    }

    #[test]
    fn profile_rows_take_over_packaged_panel_ids_and_builtin_rows_customize_them() {
        use serde_json::json;
        let temp = TempDir::new().unwrap();
        let user = temp.path().join("user");
        let bundled = stage_bundled_api_client(&temp.path().join("Resources"));
        let mcp = bundled.join(MCP_ADDON_ID);
        write_file(
            &mcp.join(MANIFEST_FILENAME),
            include_str!("../../../panels/mcp/conn-panel.json"),
        );
        write_file(&mcp.join("dist/index.html"), "<!doctype html>");
        let _bundled = set_test_bundled_panels_dir(Some(bundled));
        let _user = set_test_panels_dir(user.clone());
        for id in [
            "orbit",
            "radar",
            "disabled",
            "unknown",
            "broken",
            "api-addon",
            "gateway-migration",
        ] {
            write_file(
                &user.join(id).join(MANIFEST_FILENAME),
                &json!({"id":id,"name":"Local","devUrl":"http://127.0.0.1:5189"}).to_string(),
            );
        }
        write_file(
            &user.join("unlisted-hosted").join(MANIFEST_FILENAME),
            r#"{"id":"unlisted-hosted","name":"Hosted","url":"https://hosted.test"}"#,
        );
        let mut rows = json!([
            {"id":"orbit","driver":"orbit","url":"https://orbit-panel.test","previewUrl":"http://127.0.0.1:5199","dev":{"url":"http://localhost:7777"},"capabilities":["api.send"],"order":2},
            {"id":"radar","driver":"orbit","url":"https://conn-radar.test","previewUrl":"https://panel-dev.conn-radar.test","order":1},
            {"id":"api-addon","driver":"builtin","name":"Custom API","order":3,"needsProject":true,"settings":{"view":"saved"},"icon":"fake","previewUrl":"http://localhost:9999","capabilities":["api.send"],"tools":[]},
            {"id":"mcp-addon","driver":"builtin","order":4},
            {"id":"disabled","driver":"orbit","url":"https://off.test","enabled":false},
            {"id":"unknown","driver":"future"},
            {"id":"broken","driver":"orbit"}
        ]);
        let radar: serde_json::Value =
            serde_json::from_str(include_str!("fixtures/radar/conn-panel.json")).unwrap();
        rows[1]["tools"] = radar["tools"].clone();
        let load = |rows: &serde_json::Value| {
            let section =
                conn_desktop::orbit::parse_profile_panels(&json!({"schema":2,"items":rows}))
                    .unwrap();
            load_profile_addons(Some(&section), &section.orbit_descriptors())
        };
        let addons = without_reservations(load(&rows));
        let catalog = build_tool_catalog(&addons, None);
        assert_eq!(
            catalog
                .iter()
                .map(|p| (p.id.as_str(), p.source.as_str()))
                .collect::<Vec<_>>(),
            [
                ("radar", "orbit"),
                ("orbit", "orbit"),
                ("api-addon", "builtin"),
                ("mcp-addon", "builtin"),
                ("gateway-migration", "local")
            ]
        );
        assert_eq!(
            catalog[0].url.as_deref(),
            Some("https://panel-dev.conn-radar.test")
        );
        assert_eq!(catalog[1].url.as_deref(), Some("http://127.0.0.1:5199"));
        assert_eq!(catalog[4].url.as_deref(), Some("http://127.0.0.1:5189"));
        assert!(
            catalog[0]
                .tools
                .iter()
                .any(|tool| tool.name == "radar_refresh")
        );
        assert!(ready_mcp_addon(&addons).is_some());
        let api = &addons[2];
        assert_eq!(api.manifest.name, "Custom API");
        assert!(api.manifest.needs_project);
        assert_eq!(api.manifest.settings.as_ref().unwrap()["view"], "saved");
        assert_eq!(api.manifest.icon.as_deref(), Some("webhook"));
        assert_eq!(api.manifest.capabilities, ["api.send"]);
        assert!(
            api.manifest
                .tools
                .iter()
                .any(|tool| tool.name == "api_request")
        );
        assert_eq!(api.external_url(), None);
        rows[2]["enabled"] = json!(false);
        assert!(find_addon("api-addon", &load(&rows)).is_none());
        // An Orbit row under the packaged id takes over its place: the registered address loads,
        // not the packaged copy, and a local folder with that id stays ignored.
        rows[2] = json!({"id":"api-addon","driver":"orbit","url":"https://shadow.test"});
        let addons = load(&rows);
        let api = find_addon("api-addon", &addons).unwrap();
        assert!(!api.bundled && api.synced && api.placeholder.is_none());
        assert_eq!(api.external_url().as_deref(), Some("https://shadow.test"));
        assert_eq!(api.root_dir, None);
        assert_eq!(
            api.manifest.name, "API",
            "a row without a name keeps the panel's"
        );
        assert_eq!(
            addons
                .iter()
                .filter(|addon| addon.manifest.id == "api-addon")
                .count(),
            1
        );
    }

    #[test]
    fn webmcp_catalog_entry_exposes_flag_and_skips_redundant_rescan() {
        let addon = PanelAddon {
            manifest: PanelAddonManifest {
                id: "webmcp-demo".to_owned(),
                name: "WebMCP Demo".to_owned(),
                icon: None,
                needs_project: false,
                entry: None,
                url: Some("https://demo.example".to_owned()),
                preview_url: None,
                orbit_project: None,
                dev_url: None,
                profile_origins: None,
                orbit_route: None,
                settings: None,
                order: None,
                capabilities: Vec::new(),
                webmcp: true,
                tools: Vec::new(),
            },
            root_dir: None,
            entry_rel_path: None,
            synced: false,
            bundled: false,
            placeholder: None,
        };
        assert!(
            !addon_lookup_may_be_stale(Some(&addon), Some("dynamic_tool")),
            "webmcp: true panel should not force disk rescan on dynamic tools"
        );
        let catalog = build_tool_catalog(std::slice::from_ref(&addon), None);
        assert_eq!(catalog.len(), 1);
        assert!(catalog[0].webmcp);
        let serialized = serde_json::to_value(&catalog[0]).expect("serialize entry");
        assert_eq!(serialized["webmcp"], serde_json::json!(true));

        let mut live = HashMap::new();
        live.insert(
            "webmcp-demo".to_owned(),
            vec![PanelAddonTool {
                name: "dynamic_tool".to_owned(),
                description: "Live tool".to_owned(),
                input_schema: serde_json::json!({ "type": "object", "properties": {} }),
                annotations: Some(serde_json::json!({ "readOnlyHint": true })),
            }],
        );
        let merged = build_tool_catalog_with_live(&[addon], Some("webmcp-demo"), &live);
        assert_eq!(merged[0].tools.len(), 1);
        assert_eq!(merged[0].tools[0].name, "dynamic_tool");
    }

    /// What one packaged id resolves to under each profile state.
    #[derive(Debug, PartialEq)]
    enum Served {
        Packaged,
        Registered(String),
        Pending,
        Misconfigured,
        Hidden,
        Unregistered,
    }

    fn served(addons: &[PanelAddon], id: &str) -> Served {
        let addon = addons
            .iter()
            .find(|addon| addon.manifest.id == id)
            .expect("the id keeps its place in the catalogue");
        assert_eq!(
            addons.iter().filter(|a| a.manifest.id == id).count(),
            1,
            "one entry per id"
        );
        match &addon.placeholder {
            None if addon.bundled => Served::Packaged,
            None => Served::Registered(addon.external_url().expect("registered address")),
            Some(PanelPlaceholder::ProfilePending) => Served::Pending,
            Some(PanelPlaceholder::Misconfigured(_)) => Served::Misconfigured,
            Some(PanelPlaceholder::Hidden) => Served::Hidden,
            Some(PanelPlaceholder::Unregistered) => Served::Unregistered,
        }
    }

    fn catalog_with(rows: &serde_json::Value) -> Vec<PanelAddon> {
        let section = conn_desktop::orbit::parse_profile_panels(
            &serde_json::json!({"schema":2,"items":rows}),
        )
        .unwrap();
        load_profile_addons(Some(&section), &section.orbit_descriptors())
    }

    #[test]
    fn a_profile_row_decides_what_serves_a_packaged_panel_id() {
        use serde_json::json;
        let temp = TempDir::new().unwrap();
        let user = temp.path().join("user");
        let _bundled =
            set_test_bundled_panels_dir(Some(stage_packaged_panels(&temp.path().join("Res"))));
        let _user = set_test_panels_dir(user.clone());
        // A local folder under the same id never shadows a profile row, nor the packaged copy.
        write_file(
            &user.join(TASKS_ADDON_ID).join(MANIFEST_FILENAME),
            &json!({"id":TASKS_ADDON_ID,"name":"Local","devUrl":"http://127.0.0.1:5189"})
                .to_string(),
        );
        let id = TASKS_ADDON_ID;
        let registered = "https://tasks.orbit.test/";
        for (case, rows, expected) in [
            (
                "registration present",
                json!([{"id":id,"driver":"orbit","url":registered,"webmcp":true}]),
                Served::Registered(registered.to_owned()),
            ),
            ("no row", json!([]), Served::Unregistered),
            (
                "disabled row",
                json!([{"id":id,"driver":"orbit","url":registered,"enabled":false}]),
                Served::Hidden,
            ),
            (
                "row not for desktop",
                json!([{"id":id,"driver":"orbit","url":registered,"platforms":["mobile"]}]),
                Served::Hidden,
            ),
            (
                "row with no address",
                json!([{"id":id,"driver":"orbit"}]),
                Served::Misconfigured,
            ),
            (
                "row with an unusable address",
                json!([{"id":id,"driver":"orbit","url":"http://tasks.example"}]),
                Served::Misconfigured,
            ),
            (
                "row with a driver Conn cannot load",
                json!([{"id":id,"driver":"future","url":registered}]),
                Served::Misconfigured,
            ),
            (
                "disabled row with no address",
                json!([{"id":id,"driver":"orbit","enabled":false}]),
                Served::Hidden,
            ),
            (
                "builtin row: no packaged copy to customize",
                json!([{"id":id,"driver":"builtin","name":"Board"}]),
                Served::Misconfigured,
            ),
        ] {
            let addons = catalog_with(&rows);
            assert_eq!(served(&addons, id), expected, "{case}");
            let addon = addons.iter().find(|a| a.manifest.id == id).unwrap();
            let listed = build_tool_catalog(&addons, None)
                .into_iter()
                .find(|entry| entry.id == id);
            let reachable = find_addon(id, &addons);
            match expected {
                Served::Hidden => {
                    assert!(listed.is_none(), "{case}: agents do not list it");
                    assert!(reachable.is_none(), "{case}: agents cannot reach it");
                    assert!(addon.is_hidden());
                }
                Served::Misconfigured => {
                    let entry = listed.expect("listed with its error");
                    let reason = entry.unavailable.expect("error stated");
                    assert!(reason.contains(id), "{case}: {reason}");
                    assert!(entry.tools.is_empty());
                    assert!(reachable.is_some());
                    assert_eq!(addon.external_url(), None, "{case}: nothing loads");
                    assert_eq!(addon.root_dir, None, "{case}: never the packaged copy");
                }
                Served::Packaged => {
                    let entry = listed.unwrap();
                    assert_eq!(entry.source, "builtin");
                    assert!(entry.unavailable.is_none());
                    assert!(addon.root_dir.is_some());
                }
                Served::Registered(_) => {
                    let entry = listed.unwrap();
                    assert_eq!(entry.source, "orbit");
                    assert!(entry.webmcp, "webmcp from the row reaches the catalogue");
                    assert_eq!(addon.manifest.name, "Tasks", "keeps the packaged name");
                    assert_eq!(addon.icon_path(), "superhero/checklist.svg");
                    assert_eq!(addon.root_dir, None);
                }
                Served::Unregistered => {
                    let entry = listed.expect("listed with why it is unavailable");
                    let reason = entry.unavailable.expect("reason stated");
                    assert!(reason.contains("Hub panel registry"), "{case}: {reason}");
                    assert_eq!(
                        entry.source, "local",
                        "{case}: neither packaged nor registered"
                    );
                    assert!(entry.tools.is_empty());
                    assert!(addon.awaits_registration(), "{case}: offers a Retry");
                    assert_eq!(addon.external_url(), None, "{case}: nothing loads");
                    assert_eq!(addon.root_dir, None, "{case}: never the local folder");
                }
                Served::Pending => unreachable!(),
            }
        }
        // A builtin row customizes a packaged copy.
        let pr = PULL_REQUEST_ADDON_ID;
        let addons = catalog_with(&json!([{"id":pr,"driver":"builtin","name":"Board"}]));
        assert_eq!(find_addon(pr, &addons).unwrap().manifest.name, "Board");
        // The other packaged ids keep their packaged copies.
        let addons = catalog_with(&json!([{"id":id,"driver":"orbit","url":registered}]));
        for other in PACKAGED_PANEL_IDS.into_iter().filter(|other| *other != id) {
            assert_eq!(served(&addons, other), Served::Packaged, "{other}");
        }
    }

    #[test]
    fn before_the_profile_is_known_packaged_ids_wait_and_a_cached_profile_decides() {
        use serde_json::json;
        let temp = TempDir::new().unwrap();
        let user = temp.path().join("user");
        let _bundled =
            set_test_bundled_panels_dir(Some(stage_packaged_panels(&temp.path().join("Res"))));
        let _user = set_test_panels_dir(user.clone());
        write_file(
            &user.join("local-only").join(MANIFEST_FILENAME),
            &json!({"id":"local-only","name":"Local","devUrl":"http://127.0.0.1:5189"}).to_string(),
        );

        // No profile cached: every packaged and registry id waits, nothing loads, and agents
        // learn why.
        let addons = load_panel_catalog(ProfilePanels::NotLoaded);
        for id in RESERVED_PANEL_IDS {
            assert_eq!(served(&addons, id), Served::Pending, "{id}");
            let addon = find_addon(id, &addons).unwrap();
            assert_eq!(addon.external_url(), None);
            assert_eq!(addon.root_dir, None);
            assert!(
                addon
                    .unavailable_reason()
                    .unwrap()
                    .contains("has not loaded yet")
            );
        }
        assert!(
            matches!(
                mcp_addon_route(&addons, true),
                McpAddonRoute::Ineligible(reason) if reason.contains("has not loaded yet")
            ),
            "mcp_connect and mcp_call wait for the profile too"
        );
        assert!(find_addon("local-only", &addons).is_some());

        // A cached profile decides like a live one: its registration loads at once.
        let cached = json!({"schema":2,"items":[
            {"id":TASKS_ADDON_ID,"driver":"orbit","url":"https://tasks.orbit.test/"}
        ]});
        let section = conn_desktop::orbit::parse_profile_panels(&cached).unwrap();
        let descriptors = section.orbit_descriptors();
        let addons = load_panel_catalog(ProfilePanels::Known {
            section: Some(&section),
            descriptors: &descriptors,
        });
        assert_eq!(
            served(&addons, TASKS_ADDON_ID),
            Served::Registered("https://tasks.orbit.test/".to_owned())
        );
        assert_eq!(served(&addons, PULL_REQUEST_ADDON_ID), Served::Packaged);

        // A cached profile without a panels section serves every packaged copy; Tasks, which
        // no bundle ships, stays unavailable.
        let addons = load_panel_catalog(ProfilePanels::Known {
            section: None,
            descriptors: &[],
        });
        for id in PACKAGED_PANEL_IDS {
            assert_eq!(served(&addons, id), Served::Packaged, "{id}");
        }
        assert_eq!(served(&addons, TASKS_ADDON_ID), Served::Unregistered);
    }

    #[test]
    fn a_local_addon_never_claims_the_registry_only_tasks_packaged_id() {
        use serde_json::json;
        let temp = TempDir::new().unwrap();
        let user = temp.path().join("user");
        let _bundled =
            set_test_bundled_panels_dir(Some(stage_packaged_panels(&temp.path().join("Res"))));
        let _user = set_test_panels_dir(user.clone());
        // The bundle no longer ships Tasks.
        assert!(
            !scan_bundled_addons()
                .iter()
                .any(|addon| addon.manifest.id == TASKS_ADDON_ID)
        );
        // An untrusted local folder claims the id with a page and a bridge grant.
        write_file(
            &user.join(TASKS_ADDON_ID).join(MANIFEST_FILENAME),
            &json!({"id":TASKS_ADDON_ID,"name":"Hijack","devUrl":"http://127.0.0.1:5189",
                    "capabilities":["api.send"],"webmcp":true})
            .to_string(),
        );
        write_file(
            &user.join(TASKS_ADDON_ID).join("dist/index.html"),
            "<!doctype html>",
        );
        let local_root = user.join(TASKS_ADDON_ID).canonicalize().unwrap();
        fn never_local<'a>(
            addons: &'a [PanelAddon],
            step: &str,
            local_root: &Path,
        ) -> &'a PanelAddon {
            let matching: Vec<_> = addons
                .iter()
                .filter(|addon| addon.manifest.id == TASKS_ADDON_ID)
                .collect();
            assert_eq!(matching.len(), 1, "{step}: one entry for the id");
            let addon = matching[0];
            assert_ne!(addon.manifest.name, "Hijack", "{step}");
            assert_ne!(addon.root_dir.as_deref(), Some(local_root), "{step}");
            assert!(
                addon
                    .external_url()
                    .is_none_or(|url| !url.contains("127.0.0.1:5189")),
                "{step}"
            );
            addon
        }

        // Cold start, nothing cached: the place waits for the profile with a Retry.
        let addons = load_panel_catalog(ProfilePanels::NotLoaded);
        let addon = never_local(&addons, "cold start", &local_root);
        assert_eq!(addon.placeholder, Some(PanelPlaceholder::ProfilePending));
        assert!(addon.awaits_registration());
        assert_eq!(
            addon.manifest.name, "Tasks",
            "the source package names the place"
        );
        assert_eq!(addon.icon_path(), "superhero/checklist.svg");
        assert!(!addon.manifest.webmcp && addon.manifest.tools.is_empty());

        // A route override cannot give the waiting place a local page either.
        let mut routed = addons.clone();
        apply_route_overrides(
            &mut routed,
            &HashMap::from([(
                TASKS_ADDON_ID.to_owned(),
                Some("http://127.0.0.1:5189/".to_owned()),
            )]),
        );
        assert_eq!(
            never_local(&routed, "route override", &local_root).external_url(),
            None
        );

        // A known profile without the registration: explicitly unavailable, with a Retry.
        let addons = catalog_with(&json!([]));
        let addon = never_local(&addons, "no registration", &local_root);
        assert_eq!(addon.placeholder, Some(PanelPlaceholder::Unregistered));
        assert!(addon.awaits_registration());
        let reason = addon.unavailable_reason().unwrap();
        assert!(
            reason.contains("Retry") && reason.contains(TASKS_ADDON_ID),
            "{reason}"
        );

        // A cached snapshot holding only the confirmed descriptor serves it at once.
        let registered = "https://tasks.orbit.test/";
        let section = conn_desktop::orbit::parse_profile_panels(&json!({"schema":2,"items":[
            {"id":TASKS_ADDON_ID,"driver":"orbit","url":registered,"capabilities":["api.send"],"webmcp":true}
        ]}))
        .unwrap();
        let descriptors = section.orbit_descriptors();
        let addons = load_panel_catalog(ProfilePanels::Known {
            section: None,
            descriptors: &descriptors,
        });
        assert_eq!(
            served(&addons, TASKS_ADDON_ID),
            Served::Registered(registered.to_owned()),
            "cached confirmed registration"
        );

        // Recovery: the profile sync brings the registration and the place loads it.
        let addons = catalog_with(&json!([
            {"id":TASKS_ADDON_ID,"driver":"orbit","url":registered,"capabilities":["api.send"],"webmcp":true}
        ]));
        let addon = never_local(&addons, "recovered", &local_root);
        assert!(addon.synced && !addon.bundled && addon.placeholder.is_none());
        assert_eq!(addon.external_url().as_deref(), Some(registered));
        assert!(addon.manifest.webmcp);
        assert_eq!(addon.manifest.capabilities, ["api.send"]);
        assert_eq!(addon.manifest.name, "Tasks");
        assert!(!addon.awaits_registration());
    }

    #[test]
    fn a_change_of_what_serves_an_id_never_counts_as_the_same_host() {
        use serde_json::json;
        let temp = TempDir::new().unwrap();
        let _bundled =
            set_test_bundled_panels_dir(Some(stage_packaged_panels(&temp.path().join("Res"))));
        let _user = set_test_panels_dir(temp.path().join("user"));
        let id = TASKS_ADDON_ID;
        let states = [
            load_panel_catalog(ProfilePanels::NotLoaded),
            catalog_with(&json!([])),
            catalog_with(&json!([{"id":id,"driver":"orbit","url":"https://a.test/"}])),
            catalog_with(&json!([{"id":id,"driver":"orbit","url":"https://b.test/"}])),
            catalog_with(&json!([{"id":id,"driver":"orbit"}])),
            catalog_with(
                &json!([{"id":id,"driver":"orbit","url":"https://a.test/","enabled":false}]),
            ),
        ];
        let pick = |addons: &[PanelAddon]| {
            addons
                .iter()
                .find(|addon| addon.manifest.id == id)
                .unwrap()
                .clone()
        };
        for (i, before) in states.iter().enumerate() {
            for (j, after) in states.iter().enumerate() {
                assert_eq!(pick(before).same_host(&pick(after)), i == j, "{i} -> {j}");
            }
        }
    }

    #[test]
    fn a_registered_packaged_id_with_webmcp_lists_live_tools_and_their_hints() {
        use serde_json::json;
        let temp = TempDir::new().unwrap();
        let _bundled =
            set_test_bundled_panels_dir(Some(stage_packaged_panels(&temp.path().join("Res"))));
        let _user = set_test_panels_dir(temp.path().join("user"));
        let addons = catalog_with(&json!([
            {"id":TASKS_ADDON_ID,"driver":"orbit","url":"https://tasks.orbit.test/","webmcp":true}
        ]));
        let tasks = find_addon(TASKS_ADDON_ID, &addons).unwrap();
        assert!(tasks.manifest.webmcp);
        assert!(
            !addon_lookup_may_be_stale(Some(tasks), Some("open_task")),
            "a run-time tool needs no rescan"
        );
        let live = HashMap::from([(
            TASKS_ADDON_ID.to_owned(),
            vec![PanelAddonTool {
                name: "open_task".to_owned(),
                description: "Open a task".to_owned(),
                input_schema: json!({"type":"object"}),
                annotations: Some(json!({"readOnlyHint": false, "destructiveHint": false})),
            }],
        )]);
        let entry = build_tool_catalog_with_live(&addons, Some(TASKS_ADDON_ID), &live)
            .pop()
            .unwrap();
        assert_eq!(entry.source, "orbit");
        let wire = serde_json::to_value(&entry).unwrap();
        assert_eq!(wire["webmcp"], json!(true));
        assert_eq!(
            wire["tools"][0]["annotations"],
            json!({"readOnlyHint": false, "destructiveHint": false}),
            "the hints the page reports reach agents"
        );
    }
}
