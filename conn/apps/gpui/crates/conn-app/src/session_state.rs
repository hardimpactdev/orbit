//! Persisted desktop screen state (`session_state.json`) restored across launches and restarts.
//!
//! Keeps the last viewed thread, right-panel open/active-tab state, sidebar visibility, window
//! bounds/mode, the timeline reading positions, the sidebar scroll, the composer selection and
//! which surface had the keyboard, so restarting Conn (including via the quiet "Update ready"
//! pill) puts the user right back where they were. Bounds are validated and clamped against the
//! currently attached displays so unplugging an external monitor never leaves the window
//! off-screen.
//!
//! Every field after `window` reads leniently: a value this build does not understand (a newer
//! build's focus surface, a non-finite offset) drops only that value, never the whole file.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use conn_state::{PanelSurface, RightPanelTab, ThreadPanel};
use gpui_kit::{App, Bounds, DisplayId, Window, WindowBounds, point, px, size};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::value::RawValue;

/// File name stored beside `sidebar.json`, `theme.json`, and `drafts.json`.
pub(crate) const SESSION_STATE_FILE_NAME: &str = "session_state.json";

/// Current on-disk schema version.
pub(crate) const SESSION_STATE_VERSION: u32 = 1;

const fn default_version() -> u32 {
    SESSION_STATE_VERSION
}

/// Most per-thread reading positions a session keeps, newest first.
pub(crate) const MAX_SAVED_READING_POSITIONS: usize = 32;

/// Persisted window presentation mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum SavedWindowMode {
    #[default]
    Windowed,
    Maximized,
    Fullscreen,
}

/// Persisted window rectangle in GPUI display-local coordinates (points, top-left origin) plus the
/// display UUID it was last on.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SavedWindowBounds {
    #[serde(default)]
    pub(crate) mode: SavedWindowMode,
    pub(crate) x: f32,
    pub(crate) y: f32,
    pub(crate) width: f32,
    pub(crate) height: f32,
    /// Stable display identifier (`PlatformDisplay::uuid()`), used to reopen on the same monitor
    /// when it is still attached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) display_uuid: Option<String>,
}

impl SavedWindowBounds {
    /// The same place, as a panel group keeps it.
    #[must_use]
    pub(crate) fn into_group(self) -> conn_state::GroupWindowBounds {
        use conn_state::GroupWindowMode;
        conn_state::GroupWindowBounds {
            mode: match self.mode {
                SavedWindowMode::Windowed => GroupWindowMode::Windowed,
                SavedWindowMode::Maximized => GroupWindowMode::Maximized,
                SavedWindowMode::Fullscreen => GroupWindowMode::Fullscreen,
            },
            x: self.x,
            y: self.y,
            width: self.width,
            height: self.height,
            display_uuid: self.display_uuid,
        }
    }

    /// Where a panel group's window was.
    #[must_use]
    pub(crate) fn from_group(bounds: &conn_state::GroupWindowBounds) -> Self {
        use conn_state::GroupWindowMode;
        Self {
            mode: match bounds.mode {
                GroupWindowMode::Windowed => SavedWindowMode::Windowed,
                GroupWindowMode::Maximized => SavedWindowMode::Maximized,
                GroupWindowMode::Fullscreen => SavedWindowMode::Fullscreen,
            },
            x: bounds.x,
            y: bounds.y,
            width: bounds.width,
            height: bounds.height,
            display_uuid: bounds.display_uuid.clone(),
        }
    }
}

/// Where the reader was in one thread's timeline: the top visible entry and how far into it the
/// viewport starts (`ReadingPosition`). A thread scrolled to the bottom has none.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SavedReadingPosition {
    /// The thread's environment key (`ConnMacApp::thread_env`), empty for the primary fallback.
    pub(crate) environment: String,
    pub(crate) thread_id: String,
    pub(crate) item: String,
    pub(crate) offset_px: f32,
}

/// The composer selection of the selected thread's draft, as UTF-8 byte offsets.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SavedSelection {
    /// The thread's environment key, as [`SavedReadingPosition::environment`].
    #[serde(default)]
    pub(crate) environment: String,
    pub(crate) thread_id: String,
    pub(crate) start: usize,
    pub(crate) end: usize,
}

/// The surface that had the keyboard. Only surfaces with one unambiguous focus handle are saved.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum FocusedSurface {
    /// The composer's prompt input.
    Composer,
    /// The terminal (drawer or right-panel tab), restored only where it shows.
    Terminal,
}

/// Right-panel open state and active tab captured for launch-time restore.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SavedRightPanelState {
    pub(crate) open: bool,
    pub(crate) tab: Option<RightPanelTab>,
    /// Project-relative file path when `tab` is [`RightPanelTab::File`].
    pub(crate) file_path: Option<String>,
}

impl SavedRightPanelState {
    /// Returns `true` when there is a meaningful panel state to restore.
    #[must_use]
    pub(crate) fn has_state(&self) -> bool {
        self.open || self.tab.is_some()
    }
}

/// Persisted desktop session state (`session_state.json`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionState {
    #[serde(default = "default_version")]
    pub(crate) version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) selected_thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) selected_project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) sidebar_open: Option<bool>,
    #[serde(default)]
    pub(crate) right_panel_open: bool,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_optional_right_panel_tab"
    )]
    pub(crate) right_panel_tab: Option<RightPanelTab>,
    /// Project-relative file path when `right_panel_tab` is [`RightPanelTab::File`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) right_panel_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) window: Option<SavedWindowBounds>,
    /// Newest first, at most [`MAX_SAVED_READING_POSITIONS`], one per thread.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_reading_positions"
    )]
    pub(crate) reading_positions: Vec<SavedReadingPosition>,
    /// The thread sidebar's vertical scroll offset (GPUI: negative when scrolled down).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_sidebar_scroll_y"
    )]
    pub(crate) sidebar_scroll_y: Option<f32>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient"
    )]
    pub(crate) composer_selection: Option<SavedSelection>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient"
    )]
    pub(crate) focused_surface: Option<FocusedSurface>,
}

impl Default for SessionState {
    fn default() -> Self {
        Self {
            version: SESSION_STATE_VERSION,
            selected_thread_id: None,
            selected_project_id: None,
            sidebar_open: None,
            right_panel_open: false,
            right_panel_tab: None,
            right_panel_file: None,
            window: None,
            reading_positions: Vec::new(),
            sidebar_scroll_y: None,
            composer_selection: None,
            focused_surface: None,
        }
    }
}

impl SessionState {
    /// Default location of `session_state.json`:
    /// - `CONN_GPUI_CONFIG_DIR/session_state.json` when explicitly set (including in tests),
    /// - `None` under `cfg!(test)` when `CONN_GPUI_CONFIG_DIR` is unset,
    /// - `~/Library/Application Support/conn-gpui/session_state.json` otherwise.
    #[must_use]
    pub(crate) fn default_path() -> Option<PathBuf> {
        let config_dir = std::env::var_os("CONN_GPUI_CONFIG_DIR");
        let home = std::env::var_os("HOME");
        resolve_session_state_path(config_dir.as_deref(), home.as_deref(), cfg!(test))
    }

    /// Loads `session_state.json` from its default path, returning defaults on missing or corrupt
    /// files.
    #[must_use]
    pub(crate) fn load() -> Self {
        Self::default_path()
            .map(|path| Self::load_from(&path))
            .unwrap_or_default()
    }

    /// Loads `session_state.json` from `path`, returning defaults on missing or corrupt files.
    #[must_use]
    pub(crate) fn load_from(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|json| Self::from_json(&json))
            .unwrap_or_default()
    }

    /// Parses a JSON payload, returning `None` if malformed.
    #[must_use]
    pub(crate) fn from_json(json: &str) -> Option<Self> {
        serde_json::from_str(json).ok()
    }

    /// Serializes to pretty JSON.
    pub(crate) fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    /// Writes atomically to `path` via a `.json.tmp` staging file with `0600` permissions.
    pub(crate) fn save_to(&self, path: &Path) -> std::io::Result<()> {
        let json = self.to_json().map_err(std::io::Error::other)?;
        conn_ui::prefs::write_private_file(path, &json)
    }

    /// Extracts the saved right-panel open/tab state, if any was persisted.
    #[must_use]
    pub(crate) fn right_panel_state(&self) -> Option<SavedRightPanelState> {
        let state = SavedRightPanelState {
            open: self.right_panel_open,
            tab: self.right_panel_tab.clone(),
            file_path: self.right_panel_file.clone(),
        };
        state.has_state().then_some(state)
    }
}

/// Pure path resolver for `session_state.json`.
#[must_use]
pub(crate) fn resolve_session_state_path(
    config_dir: Option<&OsStr>,
    home: Option<&OsStr>,
    in_test: bool,
) -> Option<PathBuf> {
    if let Some(dir) = config_dir.filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(dir).join(SESSION_STATE_FILE_NAME));
    }
    if in_test {
        return None;
    }
    let home = home.filter(|h| !h.is_empty())?;
    Some(
        PathBuf::from(home)
            .join("Library/Application Support/conn-gpui")
            .join(SESSION_STATE_FILE_NAME),
    )
}

/// Tolerates unknown future tab names in `rightPanelTab` so older builds never discard the entire
/// `session_state.json` file. The retired Tasks surface (`"tasks"`, `"addon:tasks-addon"`) reads
/// as no tab.
fn deserialize_optional_right_panel_tab<'de, D>(
    deserializer: D,
) -> Result<Option<RightPanelTab>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = Option::<String>::deserialize(deserializer)?;
    Ok(raw
        .and_then(|value| RightPanelTab::from_serialized_str(&value))
        .filter(|tab| tab.addon_id() != Some(conn_state::RETIRED_TASKS_ADDON_ID)))
}

/// Tolerates any value, of any shape, by dropping just that field. The value is first taken as
/// raw JSON, which only scans it (`1e500` included), so nothing in it can fail the whole file.
fn deserialize_lenient<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let raw = Option::<Box<RawValue>>::deserialize(deserializer)?;
    Ok(raw.and_then(|raw| serde_json::from_str(raw.get()).ok()))
}

/// Keeps the well-formed reading positions only, capped and one per thread. A value that is not
/// a list reads as none; each item is read on its own.
fn deserialize_reading_positions<'de, D>(
    deserializer: D,
) -> Result<Vec<SavedReadingPosition>, D::Error>
where
    D: Deserializer<'de>,
{
    let items: Vec<Box<RawValue>> = deserialize_lenient(deserializer)?.unwrap_or_default();
    Ok(sanitize_reading_positions(
        items
            .iter()
            .filter_map(|item| serde_json::from_str(item.get()).ok()),
    ))
}

fn deserialize_sidebar_scroll_y<'de, D>(deserializer: D) -> Result<Option<f32>, D::Error>
where
    D: Deserializer<'de>,
{
    let y: Option<f32> = deserialize_lenient(deserializer)?;
    Ok(y.and_then(sidebar_scroll_to_save))
}

/// Drops non-finite offsets and repeated threads (the first wins) and keeps the newest
/// [`MAX_SAVED_READING_POSITIONS`]. `positions` comes newest first.
#[must_use]
pub(crate) fn sanitize_reading_positions(
    positions: impl IntoIterator<Item = SavedReadingPosition>,
) -> Vec<SavedReadingPosition> {
    let mut seen = std::collections::HashSet::new();
    positions
        .into_iter()
        .filter(|p| p.offset_px.is_finite())
        .filter(|p| seen.insert((p.environment.clone(), p.thread_id.clone())))
        .take(MAX_SAVED_READING_POSITIONS)
        .collect()
}

/// The sidebar scroll offset worth saving: finite and scrolled at all.
#[must_use]
pub(crate) fn sidebar_scroll_to_save(y: f32) -> Option<f32> {
    (y.is_finite() && y != 0.0).then_some(y)
}

/// Clamps a saved byte selection onto `text`: both ends inside `0..=text.len()`, on character
/// boundaries (rounded down), and in order.
#[must_use]
pub(crate) fn clamp_selection(text: &str, start: usize, end: usize) -> std::ops::Range<usize> {
    let start = text.floor_char_boundary(start);
    let end = text.floor_char_boundary(end);
    start.min(end)..start.max(end)
}

/// Applies a saved right-panel open/tab state onto `panel` when no richer per-thread panel entry
/// was restored from `thread-panels.json`.
pub(crate) fn apply_restored_right_panel(panel: &mut ThreadPanel, saved: &SavedRightPanelState) {
    panel.open = saved.open;
    let Some(tab) = &saved.tab else {
        return;
    };
    match tab {
        RightPanelTab::File => {
            if let Some(path) = saved.file_path.as_deref().filter(|p| !p.is_empty()) {
                panel.tabs.activate(PanelSurface::File(path.to_owned()));
            } else {
                panel.tabs.open(RightPanelTab::Files);
            }
        }
        // Avoid eagerly creating an empty `about:blank` browser tab while the panel is closed.
        RightPanelTab::Browser if !saved.open => {}
        other => {
            panel.tabs.open(other.clone());
        }
    }
    panel.tabs.forget_terminal_request();
}

/// Usable rectangle of one attached display in GPUI display-local coordinates.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DisplayRect {
    pub(crate) uuid: Option<String>,
    pub(crate) x: f32,
    pub(crate) y: f32,
    pub(crate) width: f32,
    pub(crate) height: f32,
    pub(crate) is_primary: bool,
}

/// Clamped and validated window bounds ready to pass to GPUI's `WindowOptions`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RestoredWindowBounds {
    pub(crate) mode: SavedWindowMode,
    pub(crate) x: f32,
    pub(crate) y: f32,
    pub(crate) width: f32,
    pub(crate) height: f32,
    /// Index into the `available_displays` slice supplied to [`clamp_window_bounds`].
    pub(crate) display_index: usize,
}

impl RestoredWindowBounds {
    /// Converts to GPUI [`WindowBounds`].
    #[must_use]
    pub(crate) fn to_gpui_window_bounds(&self) -> WindowBounds {
        let rect = Bounds::new(
            point(px(self.x), px(self.y)),
            size(px(self.width), px(self.height)),
        );
        match self.mode {
            SavedWindowMode::Windowed => WindowBounds::Windowed(rect),
            SavedWindowMode::Maximized => WindowBounds::Maximized(rect),
            SavedWindowMode::Fullscreen => WindowBounds::Fullscreen(rect),
        }
    }
}

/// Validates and clamps `saved` window bounds against `available_displays`.
///
/// - Rejects non-finite or non-positive dimensions by returning `None`.
/// - Matches `saved.display_uuid` against `available_displays`; falls back to the primary display
///   (or display `0`) when the original monitor is disconnected.
/// - Clamps width/height into `[min(min_size, display_size), display_size]`.
/// - Ensures the window origin sits inside the target display's visible area; if falling back to
///   another display and the saved rectangle would lie completely outside it, centers cleanly on
///   the fallback display.
#[must_use]
pub(crate) fn clamp_window_bounds(
    saved: &SavedWindowBounds,
    available_displays: &[DisplayRect],
    min_width: f32,
    min_height: f32,
) -> Option<RestoredWindowBounds> {
    if !saved.x.is_finite()
        || !saved.y.is_finite()
        || !saved.width.is_finite()
        || !saved.height.is_finite()
        || saved.width <= 0.0
        || saved.height <= 0.0
    {
        return None;
    }
    if available_displays.is_empty() {
        return None;
    }

    let matched_index = saved.display_uuid.as_deref().and_then(|wanted| {
        available_displays
            .iter()
            .position(|d| d.uuid.as_deref() == Some(wanted))
    });
    let same_display = matched_index.is_some();
    let display_index = matched_index.unwrap_or_else(|| {
        available_displays
            .iter()
            .position(|d| d.is_primary)
            .unwrap_or(0)
    });
    let display = &available_displays[display_index];
    if !display.x.is_finite()
        || !display.y.is_finite()
        || !display.width.is_finite()
        || !display.height.is_finite()
        || display.width <= 0.0
        || display.height <= 0.0
    {
        return None;
    }

    let effective_min_w = min_width.max(1.0).min(display.width);
    let effective_min_h = min_height.max(1.0).min(display.height);
    let width = saved.width.clamp(effective_min_w, display.width);
    let height = saved.height.clamp(effective_min_h, display.height);

    let min_x = display.x;
    let min_y = display.y;
    let max_x = display.x + (display.width - width).max(0.0);
    let max_y = display.y + (display.height - height).max(0.0);

    let completely_outside = saved.x + width <= display.x
        || saved.x >= display.x + display.width
        || saved.y + height <= display.y
        || saved.y >= display.y + display.height;

    let (x, y) = if !same_display && completely_outside {
        (
            display.x + (display.width - width).max(0.0) * 0.5,
            display.y + (display.height - height).max(0.0) * 0.5,
        )
    } else {
        (saved.x.clamp(min_x, max_x), saved.y.clamp(min_y, max_y))
    };

    Some(RestoredWindowBounds {
        mode: saved.mode,
        x,
        y,
        width,
        height,
        display_index,
    })
}

/// Resolves the startup `(WindowBounds, Option<DisplayId>)` for `main.rs`:
/// 1. `CONN_GPUI_WINDOW=x,y,width,height` always wins when set.
/// 2. Otherwise, restores and clamps `saved` against `cx.displays()`.
/// 3. Falls back to centered default bounds on the primary display.
#[must_use]
pub(crate) fn resolve_startup_window_bounds(
    env_window: Option<[f32; 4]>,
    saved: Option<&SavedWindowBounds>,
    default_width: f32,
    default_height: f32,
    min_width: f32,
    min_height: f32,
    cx: &App,
) -> (WindowBounds, Option<DisplayId>) {
    if let Some([x, y, w, h]) = env_window {
        return (
            WindowBounds::Windowed(Bounds::new(point(px(x), px(y)), size(px(w), px(h)))),
            None,
        );
    }

    if let Some(placed) =
        saved.and_then(|saved| place_on_displays(saved, min_width, min_height, cx))
    {
        return placed;
    }

    let centered = Bounds::centered(None, size(px(default_width), px(default_height)), cx);
    (WindowBounds::Windowed(centered), None)
}

/// `saved` on the displays attached now ([`clamp_window_bounds`]), ready for `WindowOptions`.
#[must_use]
pub(crate) fn place_on_displays(
    saved: &SavedWindowBounds,
    min_width: f32,
    min_height: f32,
    cx: &App,
) -> Option<(WindowBounds, Option<DisplayId>)> {
    let displays = cx.displays();
    let primary_id = cx.primary_display().map(|d| d.id());
    let rects: Vec<DisplayRect> = displays
        .iter()
        .map(|display| {
            let visible = display.visible_bounds();
            DisplayRect {
                uuid: display.uuid().ok().map(|u| u.to_string()),
                x: f32::from(visible.origin.x),
                y: f32::from(visible.origin.y),
                width: f32::from(visible.size.width),
                height: f32::from(visible.size.height),
                is_primary: Some(display.id()) == primary_id,
            }
        })
        .collect();
    let restored = clamp_window_bounds(saved, &rects, min_width, min_height)?;
    let display_id = displays.get(restored.display_index).map(|d| d.id());
    Some((restored.to_gpui_window_bounds(), display_id))
}

/// Captures the live window's current bounds, mode, and display UUID for persistence.
#[must_use]
pub(crate) fn capture_window_bounds(window: &Window, cx: &App) -> SavedWindowBounds {
    let (mode, bounds) = match window.window_bounds() {
        WindowBounds::Windowed(b) => (SavedWindowMode::Windowed, b),
        WindowBounds::Maximized(b) => (SavedWindowMode::Maximized, b),
        WindowBounds::Fullscreen(b) => (SavedWindowMode::Fullscreen, b),
    };
    let display_uuid = window
        .display(cx)
        .and_then(|d| d.uuid().ok())
        .map(|uuid| uuid.to_string());
    SavedWindowBounds {
        mode,
        x: f32::from(bounds.origin.x),
        y: f32::from(bounds.origin.y),
        width: f32::from(bounds.size.width),
        height: f32::from(bounds.size.height),
        display_uuid,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn primary_display(width: f32, height: f32) -> DisplayRect {
        DisplayRect {
            uuid: Some("display-primary".to_owned()),
            x: 0.0,
            y: 25.0,
            width,
            height,
            is_primary: true,
        }
    }

    fn external_display(width: f32, height: f32) -> DisplayRect {
        DisplayRect {
            uuid: Some("display-external".to_owned()),
            x: 0.0,
            y: 25.0,
            width,
            height,
            is_primary: false,
        }
    }

    #[test]
    fn session_state_round_trips_all_fields_over_disk() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(SESSION_STATE_FILE_NAME);

        let original = SessionState {
            version: SESSION_STATE_VERSION,
            selected_thread_id: Some("thread-42".to_owned()),
            selected_project_id: Some("proj-7".to_owned()),
            sidebar_open: Some(false),
            right_panel_open: true,
            right_panel_tab: Some(RightPanelTab::Addon(
                conn_state::MISSION_CONTROL_ADDON_ID.to_owned(),
            )),
            right_panel_file: None,
            window: Some(SavedWindowBounds {
                mode: SavedWindowMode::Fullscreen,
                x: 120.0,
                y: 80.0,
                width: 1600.0,
                height: 1000.0,
                display_uuid: Some("11111111-2222-3333-4444-555555555555".to_owned()),
            }),
            reading_positions: vec![SavedReadingPosition {
                environment: "https://conn.example".to_owned(),
                thread_id: "thread-42".to_owned(),
                item: "item-7".to_owned(),
                offset_px: -12.5,
            }],
            sidebar_scroll_y: Some(-340.0),
            composer_selection: Some(SavedSelection {
                environment: "https://conn.example".to_owned(),
                thread_id: "thread-42".to_owned(),
                start: 3,
                end: 9,
            }),
            focused_surface: Some(FocusedSurface::Terminal),
        };

        original
            .save_to(&path)
            .expect("atomic save of session_state.json should succeed");
        assert!(
            !path.with_extension("json.tmp").exists(),
            "temporary staging file must be renamed away"
        );

        let loaded = SessionState::load_from(&path);
        assert_eq!(
            loaded, original,
            "loaded session state must match saved state"
        );
    }

    #[test]
    fn session_state_reads_the_retired_tasks_tab_as_no_tab() {
        for retired in ["tasks", "addon:tasks-addon"] {
            let json = SessionState {
                right_panel_open: true,
                right_panel_tab: Some(RightPanelTab::Files),
                ..SessionState::default()
            }
            .to_json()
            .expect("serialize state")
            .replace("\"files\"", &format!("\"{retired}\""));
            let loaded = SessionState::from_json(&json).expect("the file still loads");
            assert_eq!(loaded.right_panel_tab, None, "retired `{retired}`");
            assert!(loaded.right_panel_open);
        }
    }

    #[test]
    fn session_state_round_trips_addon_and_file_tabs() {
        let addon_state = SessionState {
            right_panel_open: true,
            right_panel_tab: Some(RightPanelTab::Addon("mcp".to_owned())),
            ..SessionState::default()
        };
        let json = addon_state.to_json().expect("serialize addon state");
        assert_eq!(
            SessionState::from_json(&json),
            Some(addon_state),
            "addon right-panel tab must round-trip"
        );

        let file_state = SessionState {
            right_panel_open: true,
            right_panel_tab: Some(RightPanelTab::File),
            right_panel_file: Some("src/main.rs".to_owned()),
            ..SessionState::default()
        };
        let json = file_state.to_json().expect("serialize file state");
        assert_eq!(
            SessionState::from_json(&json),
            Some(file_state),
            "file right-panel tab and path must round-trip"
        );
    }

    #[test]
    fn missing_and_corrupt_files_fall_back_to_default() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("does-not-exist.json");
        assert_eq!(
            SessionState::load_from(&missing),
            SessionState::default(),
            "missing file should return default session state"
        );

        let corrupt = dir.path().join(SESSION_STATE_FILE_NAME);
        std::fs::write(&corrupt, "{ not valid json !!!").expect("write corrupt file");
        assert_eq!(
            SessionState::load_from(&corrupt),
            SessionState::default(),
            "corrupt json should fall back cleanly to default session state"
        );
    }

    #[test]
    fn unknown_right_panel_tab_does_not_discard_other_fields() {
        let json = r#"{
            "version": 1,
            "selectedThreadId": "thread-keep",
            "rightPanelOpen": true,
            "rightPanelTab": "future-panel-v99"
        }"#;
        let parsed = SessionState::from_json(json).expect("partial forward-compat JSON must parse");
        assert_eq!(
            parsed.selected_thread_id.as_deref(),
            Some("thread-keep"),
            "known fields must survive an unknown rightPanelTab value"
        );
        assert!(
            parsed.right_panel_open,
            "rightPanelOpen must still be preserved"
        );
        assert_eq!(
            parsed.right_panel_tab, None,
            "unknown rightPanelTab must deserialize to None rather than failing"
        );
    }

    #[test]
    fn path_resolution_respects_config_dir_and_test_guard() {
        assert_eq!(
            resolve_session_state_path(None, Some(OsStr::new("/Users/tester")), true),
            None,
            "default path must be disabled under cfg!(test) when CONN_GPUI_CONFIG_DIR is unset"
        );
        assert_eq!(
            resolve_session_state_path(
                Some(OsStr::new("/tmp/custom-conn")),
                Some(OsStr::new("/Users/tester")),
                true,
            ),
            Some(PathBuf::from("/tmp/custom-conn/session_state.json")),
            "explicit CONN_GPUI_CONFIG_DIR must be honored even under cfg!(test)"
        );
        assert_eq!(
            resolve_session_state_path(None, Some(OsStr::new("/Users/tester")), false),
            Some(PathBuf::from(
                "/Users/tester/Library/Application Support/conn-gpui/session_state.json"
            )),
            "production path must default to ~/Library/Application Support/conn-gpui/session_state.json"
        );
    }

    #[test]
    fn clamp_preserves_valid_bounds_on_matching_display() {
        let displays = vec![
            primary_display(1512.0, 957.0),
            external_display(2560.0, 1415.0),
        ];
        let saved = SavedWindowBounds {
            mode: SavedWindowMode::Windowed,
            x: 200.0,
            y: 100.0,
            width: 1440.0,
            height: 900.0,
            display_uuid: Some("display-external".to_owned()),
        };

        let restored = clamp_window_bounds(&saved, &displays, 760.0, 480.0)
            .expect("valid bounds on matching display must restore");
        assert_eq!(
            restored.display_index, 1,
            "should target matching external display"
        );
        assert_eq!(restored.mode, SavedWindowMode::Windowed, "mode preserved");
        assert_eq!(restored.x, 200.0, "x preserved");
        assert_eq!(restored.y, 100.0, "y preserved");
        assert_eq!(restored.width, 1440.0, "width preserved");
        assert_eq!(restored.height, 900.0, "height preserved");
    }

    #[test]
    fn clamp_recovers_window_from_disconnected_external_monitor() {
        // Previously on a 3840x2160 external monitor at (2000, 400), size 2200x1400.
        // Now only the 1512x957 laptop display is attached.
        let displays = vec![primary_display(1512.0, 957.0)];
        let saved = SavedWindowBounds {
            mode: SavedWindowMode::Windowed,
            x: 2000.0,
            y: 400.0,
            width: 2200.0,
            height: 1400.0,
            display_uuid: Some("display-disconnected-4k".to_owned()),
        };

        let restored = clamp_window_bounds(&saved, &displays, 760.0, 480.0)
            .expect("disconnected monitor bounds must clamp onto primary display");
        assert_eq!(restored.display_index, 0, "falls back to primary display");
        assert_eq!(
            restored.width, 1512.0,
            "oversized width clamped to display width"
        );
        assert_eq!(
            restored.height, 957.0,
            "oversized height clamped to display height"
        );
        assert_eq!(restored.x, 0.0, "x clamped onto visible primary display");
        assert_eq!(
            restored.y, 25.0,
            "y clamped below menu bar onto visible primary display"
        );
    }

    #[test]
    fn clamp_centers_completely_offscreen_window_on_fallback_display() {
        let displays = vec![primary_display(1440.0, 900.0)];
        let saved = SavedWindowBounds {
            mode: SavedWindowMode::Windowed,
            x: 2800.0,
            y: -1500.0,
            width: 1000.0,
            height: 700.0,
            display_uuid: Some("gone-monitor".to_owned()),
        };

        let restored = clamp_window_bounds(&saved, &displays, 760.0, 480.0)
            .expect("off-screen bounds must recover on fallback display");
        assert_eq!(
            restored.x, 220.0,
            "should center horizontally on fallback display"
        );
        assert_eq!(
            restored.y, 125.0,
            "should center vertically inside visible_bounds (y=25..925)"
        );
        assert_eq!(restored.width, 1000.0, "fits width without shrinking");
        assert_eq!(restored.height, 700.0, "fits height without shrinking");
    }

    #[test]
    fn clamp_pulls_partially_offscreen_window_back_inside_same_display() {
        let displays = vec![primary_display(1440.0, 875.0)];
        let saved = SavedWindowBounds {
            mode: SavedWindowMode::Maximized,
            x: 1000.0,
            y: 600.0,
            width: 900.0,
            height: 600.0,
            display_uuid: Some("display-primary".to_owned()),
        };

        let restored = clamp_window_bounds(&saved, &displays, 760.0, 480.0)
            .expect("partially off-screen bounds must clamp inside display");
        assert_eq!(
            restored.mode,
            SavedWindowMode::Maximized,
            "maximized mode preserved"
        );
        assert_eq!(restored.x, 540.0, "right edge clamped to 1440 (540 + 900)");
        assert_eq!(
            restored.y, 300.0,
            "bottom edge clamped to 900 (25 + 875 - 600 = 300)"
        );
    }

    #[test]
    fn clamp_enforces_minimum_size_and_rejects_invalid_values() {
        let displays = vec![primary_display(1440.0, 900.0)];

        let tiny = SavedWindowBounds {
            mode: SavedWindowMode::Windowed,
            x: 50.0,
            y: 50.0,
            width: 100.0,
            height: 100.0,
            display_uuid: Some("display-primary".to_owned()),
        };
        let restored = clamp_window_bounds(&tiny, &displays, 760.0, 480.0)
            .expect("tiny positive bounds should clamp up to min size");
        assert_eq!(restored.width, 760.0, "width raised to minimum");
        assert_eq!(restored.height, 480.0, "height raised to minimum");

        let zero_size = SavedWindowBounds {
            width: 0.0,
            ..tiny.clone()
        };
        assert_eq!(
            clamp_window_bounds(&zero_size, &displays, 760.0, 480.0),
            None,
            "zero width must be rejected"
        );

        let nan_origin = SavedWindowBounds {
            x: f32::NAN,
            ..tiny
        };
        assert_eq!(
            clamp_window_bounds(&nan_origin, &displays, 760.0, 480.0),
            None,
            "non-finite coordinates must be rejected"
        );
    }

    #[test]
    fn apply_restored_right_panel_handles_tabs_files_and_closed_browser() {
        let mut panel = ThreadPanel::default();
        apply_restored_right_panel(
            &mut panel,
            &SavedRightPanelState {
                open: true,
                tab: Some(RightPanelTab::Database),
                file_path: None,
            },
        );
        assert!(panel.open, "right panel should open");
        assert_eq!(
            panel.tabs.active(),
            Some(&PanelSurface::Kind(RightPanelTab::Database)),
            "database tab should be active"
        );

        let mut file_panel = ThreadPanel::default();
        apply_restored_right_panel(
            &mut file_panel,
            &SavedRightPanelState {
                open: true,
                tab: Some(RightPanelTab::File),
                file_path: Some("Cargo.toml".to_owned()),
            },
        );
        assert_eq!(
            file_panel.tabs.active(),
            Some(&PanelSurface::File("Cargo.toml".to_owned())),
            "file surface should restore its path"
        );

        let mut closed_browser = ThreadPanel::default();
        apply_restored_right_panel(
            &mut closed_browser,
            &SavedRightPanelState {
                open: false,
                tab: Some(RightPanelTab::Browser),
                file_path: None,
            },
        );
        assert!(!closed_browser.open, "closed panel must remain closed");
        assert!(
            closed_browser.tabs.tabs().is_empty(),
            "closed browser state must not spawn a blank browser tab"
        );
    }

    #[test]
    fn legacy_v1_file_without_view_state_loads_with_defaults() {
        let json = r#"{
            "version": 1,
            "selectedThreadId": "thread-old",
            "sidebarOpen": true,
            "rightPanelOpen": false
        }"#;
        let parsed = SessionState::from_json(json).expect("a v1 file from before view state");
        assert_eq!(parsed.selected_thread_id.as_deref(), Some("thread-old"));
        assert!(parsed.reading_positions.is_empty());
        assert_eq!(parsed.sidebar_scroll_y, None);
        assert_eq!(parsed.composer_selection, None);
        assert_eq!(parsed.focused_surface, None);
        let json = SessionState::default()
            .to_json()
            .expect("serialize default");
        for key in [
            "readingPositions",
            "sidebarScrollY",
            "composerSelection",
            "focusedSurface",
        ] {
            assert!(!json.contains(key), "empty {key} is not written");
        }
    }

    #[test]
    fn view_state_round_trips_and_uses_camel_case() {
        let state = SessionState {
            reading_positions: vec![SavedReadingPosition {
                environment: String::new(),
                thread_id: "t".to_owned(),
                item: "i".to_owned(),
                offset_px: 4.0,
            }],
            sidebar_scroll_y: Some(-12.0),
            composer_selection: Some(SavedSelection {
                environment: String::new(),
                thread_id: "t".to_owned(),
                start: 0,
                end: 2,
            }),
            focused_surface: Some(FocusedSurface::Composer),
            ..SessionState::default()
        };
        let json = state.to_json().expect("serialize");
        assert!(json.contains(r#""offsetPx": 4.0"#), "{json}");
        assert!(json.contains(r#""focusedSurface": "composer""#), "{json}");
        assert_eq!(SessionState::from_json(&json), Some(state));
    }

    #[test]
    fn unknown_focus_and_malformed_view_state_drop_only_that_field() {
        let json = r#"{
            "version": 1,
            "selectedThreadId": "thread-keep",
            "focusedSurface": "rightPanelBrowser",
            "composerSelection": { "threadId": "thread-keep", "start": -1, "end": "x" },
            "sidebarScrollY": 1e60,
            "readingPositions": [
                { "environment": "", "threadId": "a", "item": "i", "offsetPx": 1e60 },
                { "environment": "", "threadId": "b", "item": "i", "offsetPx": null },
                { "threadId": "c" },
                { "environment": "", "threadId": "d", "item": "i", "offsetPx": 8 }
            ]
        }"#;
        let parsed = SessionState::from_json(json).expect("the rest of the file still loads");
        assert_eq!(parsed.selected_thread_id.as_deref(), Some("thread-keep"));
        assert_eq!(
            parsed.focused_surface, None,
            "unknown surface reads as none"
        );
        assert_eq!(
            parsed.composer_selection, None,
            "malformed selection dropped"
        );
        assert_eq!(parsed.sidebar_scroll_y, None, "infinite scroll dropped");
        let threads: Vec<_> = parsed
            .reading_positions
            .iter()
            .map(|p| p.thread_id.as_str())
            .collect();
        assert_eq!(
            threads,
            ["d"],
            "only the finite, complete position survives"
        );

        let null_scroll = r#"{ "sidebarScrollY": null, "readingPositions": null }"#;
        let parsed = SessionState::from_json(null_scroll).expect("nulls load");
        assert_eq!(parsed.sidebar_scroll_y, None);
        assert!(parsed.reading_positions.is_empty());
    }

    #[test]
    fn any_malformed_view_field_keeps_the_rest_of_the_file() {
        let valid = r#"{ "environment": "", "threadId": "t1", "item": "i", "offsetPx": 2 }"#;
        let cases = [
            r#""readingPositions": {}"#.to_owned(),
            r#""readingPositions": "bad""#.to_owned(),
            r#""readingPositions": 1e500"#.to_owned(),
            format!(
                r#""readingPositions": [123, {valid}, {{ "threadId": "t2", "offsetPx": 1e500 }}]"#
            ),
            r#""sidebarScrollY": "bad""#.to_owned(),
            r#""sidebarScrollY": 1e500"#.to_owned(),
            r#""composerSelection": []"#.to_owned(),
            r#""composerSelection": { "threadId": "t", "start": 1e500, "end": 2 }"#.to_owned(),
            r#""focusedSurface": 42"#.to_owned(),
            r#""focusedSurface": { "deep": [1e500] }"#.to_owned(),
        ];
        for case in cases {
            let json = format!(r#"{{ "version": 1, "selectedThreadId": "keep", {case} }}"#);
            let parsed = SessionState::from_json(&json)
                .unwrap_or_else(|| panic!("{case} must not fail the whole file"));
            assert_eq!(parsed.selected_thread_id.as_deref(), Some("keep"), "{case}");
            assert_eq!(parsed.sidebar_scroll_y, None, "{case}");
            assert_eq!(parsed.composer_selection, None, "{case}");
            assert_eq!(parsed.focused_surface, None, "{case}");
            let kept: Vec<_> = parsed
                .reading_positions
                .iter()
                .map(|p| p.thread_id.as_str())
                .collect();
            let expected: &[&str] = if case.contains("123") { &["t1"] } else { &[] };
            assert_eq!(kept, expected, "{case}: only valid items survive");
        }
        let legacy = r#"{ "composerSelection": { "threadId": "t", "start": 1, "end": 2 } }"#;
        let parsed = SessionState::from_json(legacy).expect("selection without an environment");
        assert_eq!(
            parsed.composer_selection.map(|s| s.environment),
            Some(String::new())
        );
    }

    #[test]
    fn reading_positions_are_capped_deduplicated_and_finite() {
        let position = |thread: usize, offset: f32| SavedReadingPosition {
            environment: "env".to_owned(),
            thread_id: format!("t-{thread}"),
            item: "i".to_owned(),
            offset_px: offset,
        };
        let mut input = vec![position(0, f32::NAN), position(1, 1.0), position(1, 2.0)];
        input.extend((2..60).map(|n| position(n, 0.0)));
        input.push(position(99, f32::INFINITY));
        let kept = sanitize_reading_positions(input);
        assert_eq!(kept.len(), MAX_SAVED_READING_POSITIONS);
        assert_eq!(kept[0], position(1, 1.0), "newest entry per thread wins");
        assert!(kept.iter().all(|p| p.offset_px.is_finite()));
        assert_eq!(kept[MAX_SAVED_READING_POSITIONS - 1].thread_id, "t-32");

        let over_cap: Vec<serde_json::Value> = (0..40)
            .map(|n| {
                serde_json::json!({
                    "environment": "", "threadId": format!("t-{n}"), "item": "i", "offsetPx": 1
                })
            })
            .collect();
        let json = serde_json::json!({ "readingPositions": over_cap }).to_string();
        let parsed = SessionState::from_json(&json).expect("parse");
        assert_eq!(parsed.reading_positions.len(), MAX_SAVED_READING_POSITIONS);
    }

    #[test]
    fn sidebar_scroll_saves_only_finite_scrolled_offsets() {
        assert_eq!(sidebar_scroll_to_save(-120.0), Some(-120.0));
        assert_eq!(sidebar_scroll_to_save(0.0), None);
        assert_eq!(sidebar_scroll_to_save(-0.0), None);
        assert_eq!(sidebar_scroll_to_save(f32::NAN), None);
        assert_eq!(sidebar_scroll_to_save(f32::NEG_INFINITY), None);
    }

    #[test]
    fn selection_clamps_to_utf8_boundaries_bounds_and_order() {
        // "a" (1) + "é" (2) + "😀" (4) + "b" (1): boundaries at 0, 1, 3, 7, 8.
        let text = "aé😀b";
        assert_eq!(clamp_selection(text, 1, 3), 1..3, "valid range kept");
        assert_eq!(
            clamp_selection(text, 2, 5),
            1..3,
            "inside é and 😀 round down"
        );
        assert_eq!(
            clamp_selection(text, 4, 6),
            3..3,
            "inside the emoji collapses"
        );
        assert_eq!(
            clamp_selection(text, 7, 100),
            7..8,
            "end past the text clamps"
        );
        assert_eq!(clamp_selection(text, 100, 200), 8..8, "both past the text");
        assert_eq!(clamp_selection(text, 8, 1), 1..8, "inverted range reorders");
        assert_eq!(clamp_selection("", 3, 1), 0..0, "empty text");
    }
}
