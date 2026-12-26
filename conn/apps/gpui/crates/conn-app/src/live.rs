//! The live `conn-server` connection: a dedicated Tokio runtime (GPUI's main thread has none),
//! how launch starts, and the theme the app starts with.
//!
//! Launch never connects to a server on its own. A saved Orbit Node or Instance session waits
//! for the Hub to confirm it; with none, the window shows the demo fixture, which stays offline
//! only when Orbit sync is off or demo mode is forced. Legacy direct-server state
//! (`server.json`) and the old direct env vars are ignored.
//!
//! Environment:
//! - `CONN_GPUI_DEMO=1`: always run on the offline demo fixture.
//! - `CONN_GPUI_THEME`: a built-in theme id (default `dark-mono`, Nick's dark theme).

use conn_theme::{ThemeDefinition, Tokens};
pub(crate) use conn_ui::RT;

/// Returns `true` when `CONN_GPUI_DEMO=1` explicitly forces the offline demo fixture.
pub(crate) fn demo_mode_enabled() -> bool {
    std::env::var("CONN_GPUI_DEMO")
        .map(|v| matches!(v.trim(), "1" | "true" | "on" | "yes"))
        .unwrap_or(false)
}

/// A server a test window connects to as it opens. Launch itself never builds one: the live app
/// connects only to Orbit targets the Hub confirms.
pub(crate) struct StartupServer {
    pub(crate) config: conn_client::ServerConfig,
    pub(crate) label: Option<String>,
    pub(crate) orbit_server_id: Option<String>,
}

/// How the window starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Launch {
    /// The offline demo fixture, with no connection and none to come: `CONN_GPUI_DEMO`, or Orbit
    /// sync off.
    Demo,
    /// The demo fixture while Orbit sync runs without a saved session (first run, or after a
    /// rejected bearer): the first Orbit fetch may still connect a Hub-confirmed Node.
    DemoUntilOrbit,
    /// Empty and unconnected until the first Orbit fetch confirms the saved session with the
    /// Hub (`ConnMacApp::finish_orbit_fetch`).
    AwaitOrbit,
}

/// How launch starts: `CONN_GPUI_DEMO` or Orbit sync off stays offline, else a saved Orbit
/// session waits for the Hub, else the demo fixture shows until Orbit may connect.
fn launch_for(demo: bool, orbit_sync: bool, saved_orbit_session: bool) -> Launch {
    if demo || !orbit_sync {
        Launch::Demo
    } else if saved_orbit_session {
        Launch::AwaitOrbit
    } else {
        Launch::DemoUntilOrbit
    }
}

/// How this launch starts, from `CONN_GPUI_DEMO`, Orbit sync and the saved Orbit sessions.
pub(crate) fn launch() -> Launch {
    launch_for(
        demo_mode_enabled(),
        orbit_sync_at_launch(),
        has_saved_orbit_session(),
    )
}

#[cfg(not(test))]
fn orbit_sync_at_launch() -> bool {
    crate::orbit_sync::orbit_sync_enabled_by_env()
}

#[cfg(test)]
thread_local! {
    /// Whether launch counts Orbit sync as on, for windows a test opens on this thread. Orbit
    /// sync itself stays off under `cfg(test)`, so nothing reaches a Hub.
    pub(crate) static ORBIT_SYNC_AT_LAUNCH_FOR_TEST: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn orbit_sync_at_launch() -> bool {
    ORBIT_SYNC_AT_LAUNCH_FOR_TEST.get()
}

/// Whether an active saved Orbit session with a bearer exists and Orbit sync runs.
fn has_saved_orbit_session() -> bool {
    if !crate::orbit_sync::orbit_sync_enabled_by_env() {
        return false;
    }
    let store = conn_desktop::orbit::OrbitSessionStore::load_default();
    store
        .active_server_id
        .as_deref()
        .and_then(|id| store.sessions.get(id))
        .is_some_and(|session| !session.bearer.trim().is_empty())
}

/// `CONN_GPUI_THEME`: a built-in theme id that overrides the saved choice at launch.
pub(crate) fn theme_from_env() -> Option<String> {
    std::env::var("CONN_GPUI_THEME").ok()
}

/// The built-in theme for a first run with nothing saved: Dark Mono.
pub(crate) fn default_theme() -> ThemeDefinition {
    conn_theme::theme_by_id("dark-mono")
        .or_else(|| conn_theme::builtin_themes().into_iter().next())
        .unwrap_or_else(|| ThemeDefinition {
            id: "empty".into(),
            name: "Empty".into(),
            appearance: conn_theme::Appearance::Dark,
            roles: std::collections::BTreeMap::new(),
        })
}

/// Tokens for a theme id, if it is a built-in theme.
pub(crate) fn tokens_for(theme_id: &str) -> Option<(ThemeDefinition, Tokens)> {
    let theme = conn_theme::theme_by_id(theme_id)?;
    let tokens = Tokens::derive(&theme);
    Some((theme, tokens))
}

/// `CONN_GPUI_WINDOW=x,y,width,height` in points, if set and valid.
pub(crate) fn window_from_env() -> Option<[f32; 4]> {
    let raw = std::env::var("CONN_GPUI_WINDOW").ok()?;
    let parts: Vec<f32> = raw
        .split(',')
        .map(|p| p.trim().parse::<f32>())
        .collect::<Result<_, _>>()
        .ok()?;
    match parts.as_slice() {
        [x, y, w, h] if *w > 0.0 && *h > 0.0 => Some([*x, *y, *w, *h]),
        _ => None,
    }
}

/// `CONN_GPUI_THEME_FILE`: a Conn theme JSON file to use and to watch for edits (dev loop).
pub(crate) fn theme_file_from_env() -> Option<std::path::PathBuf> {
    std::env::var_os("CONN_GPUI_THEME_FILE").map(std::path::PathBuf::from)
}

/// Reads and parses a Conn theme JSON file into its definition and tokens.
pub(crate) fn load_theme_file(path: &std::path::Path) -> Result<(ThemeDefinition, Tokens), String> {
    let json = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let id = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("theme-file")
        .to_owned();
    let theme = conn_theme::parse_theme_json(&id, &json).map_err(|e| e.to_string())?;
    let tokens = Tokens::derive(&theme);
    Ok((theme, tokens))
}

#[cfg(test)]
mod launch_tests {
    use super::{Launch, launch_for};

    #[test]
    fn orbit_sync_off_runs_the_offline_demo_fixture() {
        assert_eq!(launch_for(false, false, false), Launch::Demo);
    }

    #[test]
    fn nothing_saved_with_orbit_sync_shows_the_fixture_until_orbit_connects() {
        assert_eq!(launch_for(false, true, false), Launch::DemoUntilOrbit);
    }

    #[test]
    fn demo_mode_runs_offline_even_with_a_saved_orbit_session() {
        assert_eq!(launch_for(true, true, true), Launch::Demo);
        assert_eq!(launch_for(true, true, false), Launch::Demo);
        assert_eq!(launch_for(true, false, false), Launch::Demo);
    }

    #[test]
    fn a_saved_orbit_session_waits_for_the_hub() {
        assert_eq!(launch_for(false, true, true), Launch::AwaitOrbit);
    }
}
