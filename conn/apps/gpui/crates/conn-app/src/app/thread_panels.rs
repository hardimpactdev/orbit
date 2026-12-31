//! Every thread's right panel saved to disk (`persist` of Conn's `rightPanelStore`), so tabs,
//! open state, maximize, the terminal drawer and the width come back after a restart. What
//! the panels hold is `conn_state::ThreadPanels`; this file reads and writes it, with the
//! environment id the primary server reported last.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use conn_desktop::orbit::ThreadTabsSync;
use conn_state::{
    RightPanelTabs, SavedThreadPanels, ThreadPanel, ThreadPanels, normalize_retired_panel_tabs,
};
use futures::FutureExt as _;
use futures::future::Shared;
use gpui_kit::{Context, Task};
use serde::{Deserialize, Serialize};

use super::ConnMacApp;
use super::tab_sync::ProfileTabs;

/// How long after the last change the panels are written (a page navigating, a seam drag).
pub(super) const THREAD_PANEL_SAVE_DELAY: Duration = Duration::from_millis(500);
/// How long a failed write waits before it is tried again.
const THREAD_PANEL_RETRY_DELAY: Duration = Duration::from_secs(5);
/// The primary's environment key before any server ever said who it is (a first launch).
pub(super) const UNKNOWN_PRIMARY: &str = "unknown-primary";

/// Where the panels are saved: beside the drafts, so `CONN_GPUI_CONFIG_DIR` and tests (no
/// file at all) cover both.
pub(super) fn thread_panels_file_path() -> Option<PathBuf> {
    crate::drafts::drafts_file_path().map(|path| path.with_file_name("thread-panels.json"))
}

/// The panels file: the bound profile's panels in the form an older build reads, and beside them
/// what sharing them with other Macs needs. One write holds both, so a restart never finds tabs
/// without what they last shared.
#[derive(Clone, Debug, Default, PartialEq)]
struct PanelsFile {
    panels: SavedThreadPanels,
    sharing: SavedSharing,
}

/// The key every file since tabs were shared has.
const SHARING_KEY: &str = "tabsSync";

/// The part of the file an older build leaves out: the tabs then join their profile again.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct SavedSharing {
    /// The Orbit profile the panels belong to.
    #[serde(skip_serializing_if = "Option::is_none")]
    tabs_profile: Option<i64>,
    /// The first profile this Mac bound ([`super::tab_sync::TabSync::first_profile`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    first_profile: Option<i64>,
    tabs_sync: ThreadTabsSync,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    other_profiles: Vec<SavedProfile>,
}

/// The panels of a profile that is not bound now.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct SavedProfile {
    profile: i64,
    panels: SavedThreadPanels,
    sync: ThreadTabsSync,
}

impl PanelsFile {
    fn to_json(&self) -> String {
        #[derive(Serialize)]
        struct File<'a> {
            #[serde(flatten)]
            panels: &'a SavedThreadPanels,
            #[serde(flatten)]
            sharing: &'a SavedSharing,
        }
        serde_json::to_string(&File {
            panels: &self.panels,
            sharing: &self.sharing,
        })
        .unwrap_or_default()
    }

    /// `None` for another format. Sharing state this build cannot read costs only itself.
    fn from_json(json: &str) -> Option<Self> {
        let mut file = Self {
            panels: SavedThreadPanels::from_json(json)?,
            sharing: serde_json::from_str(json).unwrap_or_default(),
        };
        let older = serde_json::from_str::<serde_json::Value>(json)
            .is_ok_and(|file| file.get(SHARING_KEY).is_none());
        if older {
            file.panels.name_browser_pages();
        }
        normalize_retired_panel_tabs(&mut file.panels);
        file.sharing.tabs_sync.translate_retired_tabs();
        for other in &mut file.sharing.other_profiles {
            normalize_retired_panel_tabs(&mut other.panels);
            other.sync.translate_retired_tabs();
        }
        Some(file)
    }
}

/// A write on the background executor and the layout it writes.
struct InFlight {
    layout: PanelsFile,
    /// `None` when a newer write of the file landed first.
    done: Shared<Task<Option<bool>>>,
}

/// The panels' saving state. One write runs at a time; what changes meanwhile follows it.
#[derive(Default)]
pub(super) struct PanelSaves {
    pub(super) path: Option<PathBuf>,
    /// The layout on disk, recorded once its write's rename succeeded.
    written: Option<PanelsFile>,
    /// The pending debounced save; replacing it restarts the delay.
    scheduled: Option<Task<()>>,
    in_flight: Option<InFlight>,
    /// A change came while a write was in flight: write again when it ends.
    dirty: bool,
    /// The app is quitting: the quit hook writes the rest, nothing new starts.
    quitting: bool,
    #[cfg(test)]
    writes: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl PanelSaves {
    pub(super) fn new(path: Option<PathBuf>) -> Self {
        Self {
            path,
            ..Self::default()
        }
    }
}

impl ConnMacApp {
    /// Reads the saved panels, and the primary's last environment id, which keys its panels
    /// until the server confirms it. A file of another format is set aside once as `.bak`, and
    /// the panels start empty.
    pub(super) fn restore_thread_panels(&mut self, cx: &mut Context<'_, Self>) {
        let Some(path) = self.panel_saves.path.clone() else {
            return;
        };
        let Ok(json) = std::fs::read_to_string(&path) else {
            return;
        };
        let Some(saved) = PanelsFile::from_json(&json) else {
            let backup = path.with_extension("json.bak");
            if !backup.exists()
                && let Err(error) = std::fs::rename(&path, &backup)
            {
                eprintln!("could not set aside the old thread panels file: {error}");
            }
            return;
        };
        self.primary_environment = saved.panels.primary_environment.clone();
        self.panel_saves.written = Some(saved.clone());
        let pages = self
            .thread_panels
            .restore(saved.panels, &mut self.right_panel_tabs);
        self.restore_sharing(saved.sharing, pages, cx);
    }

    /// Restores what the panels last shared, the other profiles' panels, and where each tab was.
    fn restore_sharing(
        &mut self,
        saved: SavedSharing,
        mut pages: Vec<(conn_state::BrowserTabId, String)>,
        cx: &mut Context<'_, Self>,
    ) {
        let mut others = BTreeMap::new();
        for other in saved.other_profiles {
            let mut panels = ThreadPanels::default();
            // One window holds every profile's pages, so no two tabs may share an id.
            panels.number_browsers_after(&self.thread_panels);
            pages.extend(panels.restore(other.panels, &mut RightPanelTabs::default()));
            self.thread_panels.number_browsers_after(&panels);
            let sync = other.sync;
            others.insert(other.profile, ProfileTabs { panels, sync });
        }
        self.thread_panels
            .number_browsers_with(&mut self.right_panel_tabs);
        self.right_panel.update(cx, |panel, _| {
            for (id, url) in pages {
                panel.restore_browser(id, url);
            }
        });
        let sync = self.restored_sync(saved.tabs_sync);
        let first = saved.first_profile;
        self.tab_sync
            .restore(saved.tabs_profile, first, sync, others);
        let scope = self.tab_sync.page_scope();
        self.right_panel
            .update(cx, |panel, _| panel.set_page_scope(scope));
        self.follow_restored_tabs(cx);
    }

    /// Reads the panels an update handover's outgoing app wrote last, and puts them in place
    /// of this copy's, the shown thread's too, when they differ.
    pub(super) fn reload_thread_panels(&mut self, cx: &mut Context<'_, Self>) {
        let Some(saved) = self
            .panel_saves
            .path
            .as_ref()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .and_then(|json| PanelsFile::from_json(&json))
        else {
            return;
        };
        if self.current_thread_panels(cx) == saved {
            return;
        }
        self.primary_environment = saved.panels.primary_environment.clone();
        self.panel_saves.written = Some(saved.clone());
        let pages = self
            .thread_panels
            .restore_replacing(saved.panels, &mut self.right_panel_tabs);
        self.restore_sharing(saved.sharing, pages, cx);
        self.sync_chat(cx);
    }

    /// The user or an agent changed a panel here: writes every thread's panel a little after the
    /// last change, off the UI thread, and shares the tabs with the user's other Macs.
    pub(super) fn save_thread_panels(&mut self, cx: &mut Context<'_, Self>) {
        self.note_pages(cx);
        self.save_adopted_panels(cx);
        self.share_tabs_soon(cx);
    }

    /// Writes the panels like [`Self::save_thread_panels`], after a change that came from another
    /// Mac.
    pub(super) fn save_adopted_panels(&mut self, cx: &mut Context<'_, Self>) {
        self.schedule_thread_panel_save(THREAD_PANEL_SAVE_DELAY, cx);
        self.schedule_session_state_save(cx);
    }

    /// Writes `thread-panels.json` synchronously on the calling thread when dirty (used right
    /// before relaunching for an update). Whether the panels are on disk.
    pub(super) fn flush_thread_panels_sync(&mut self, cx: &mut Context<'_, Self>) -> bool {
        self.panel_saves.scheduled = None;
        let Some(path) = self
            .panel_saves
            .path
            .clone()
            .filter(|_| crate::handover::saves_allowed())
        else {
            return true;
        };
        self.note_pages(cx);
        let layout = self.current_thread_panels(cx);
        // A write in flight may hold another layout (A, then B in flight, then A again).
        if self.panel_saves.in_flight.is_none()
            && self.panel_saves.written.as_ref() == Some(&layout)
        {
            return true;
        }
        let landed = write_layout_in_order(&path, &layout.to_json(), next_write());
        if landed == Some(true) {
            self.panel_saves.written = Some(layout);
            self.panel_saves.dirty = false;
        }
        // One that a newer write overtook is on disk in that.
        landed.unwrap_or(true)
    }

    fn schedule_thread_panel_save(&mut self, delay: Duration, cx: &mut Context<'_, Self>) {
        if self.panel_saves.path.is_none()
            || self.panel_saves.quitting
            || !crate::handover::saves_allowed()
        {
            return;
        }
        self.panel_saves.scheduled = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let _ = this.update(cx, |app, cx| app.flush_thread_panels(cx));
        }));
    }

    /// The layout as it is now, as written to disk.
    fn current_thread_panels(&self, cx: &gpui_kit::App) -> PanelsFile {
        let shown = self.shown_thread_panel();
        let panel = self.right_panel.read(cx);
        let address = |id| panel.saved_address(id, cx);
        let mut panels = self.thread_panels.save(&shown, address);
        panels.primary_environment = self.primary_environment.clone();
        let others = self.tab_sync.others.iter();
        let other_profiles = others
            .map(|(profile, tabs)| SavedProfile {
                profile: *profile,
                panels: tabs.panels.save(&ThreadPanel::default(), address),
                sync: tabs.sync.clone(),
            })
            .collect();
        PanelsFile {
            panels,
            sharing: SavedSharing {
                tabs_profile: self.tab_sync.profile,
                first_profile: self.tab_sync.first_profile,
                tabs_sync: self.tab_sync.sync.clone(),
                other_profiles,
            },
        }
    }

    /// Starts a background write of the current layout, unless it is on disk already or a
    /// write is running (then it follows that one).
    pub(super) fn flush_thread_panels(&mut self, cx: &mut Context<'_, Self>) {
        self.panel_saves.scheduled = None;
        let Some(path) = self.panel_saves.path.clone() else {
            return;
        };
        if self.panel_saves.quitting || !crate::handover::saves_allowed() {
            return;
        }
        if self.panel_saves.in_flight.is_some() {
            self.panel_saves.dirty = true;
            return;
        }
        self.note_pages(cx);
        let layout = self.current_thread_panels(cx);
        if self.panel_saves.written.as_ref() == Some(&layout) {
            return;
        }
        let json = layout.to_json();
        let generation = next_write();
        #[cfg(test)]
        let writes = std::sync::Arc::clone(&self.panel_saves.writes);
        let done = cx
            .background_executor()
            .spawn(async move {
                let ok = write_layout_in_order(&path, &json, generation);
                #[cfg(test)]
                writes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                ok
            })
            .shared();
        self.panel_saves.in_flight = Some(InFlight {
            layout: layout.clone(),
            done: done.clone(),
        });
        cx.spawn(async move |this, cx| {
            let ok = done.await;
            let _ = this.update(cx, |app, cx| app.finish_thread_panel_write(layout, ok, cx));
        })
        .detach();
    }

    /// A write ended. Only a write that landed counts as on disk; a failed one is tried again.
    fn finish_thread_panel_write(
        &mut self,
        layout: PanelsFile,
        landed: Option<bool>,
        cx: &mut Context<'_, Self>,
    ) {
        self.panel_saves.in_flight = None;
        // A superseded write leaves `written` to the newer one.
        let ok = landed.unwrap_or(true);
        if landed == Some(true) {
            self.panel_saves.written = Some(layout);
        }
        if std::mem::take(&mut self.panel_saves.dirty) {
            self.flush_thread_panels(cx);
        } else if !ok {
            self.schedule_thread_panel_save(THREAD_PANEL_RETRY_DELAY, cx);
        }
    }

    /// The quit hook: the write in flight finishes, then the latest layout is written if it
    /// differs from what is on disk. Runs while the app is borrowed, so the returned future
    /// touches only the file.
    pub(super) fn thread_panels_on_quit(
        &mut self,
        cx: &mut Context<'_, Self>,
    ) -> impl std::future::Future<Output = ()> + use<> {
        self.panel_saves.quitting = true;
        self.panel_saves.scheduled = None;
        let path = self
            .panel_saves
            .path
            .clone()
            .filter(|_| crate::handover::saves_allowed());
        if path.is_some() {
            self.note_pages(cx);
        }
        let latest = path.as_ref().map(|_| self.current_thread_panels(cx));
        let in_flight = self
            .panel_saves
            .in_flight
            .as_ref()
            .map(|write| (write.layout.clone(), write.done.clone()));
        let written = self.panel_saves.written.clone();
        async move {
            let (Some(path), Some(latest)) = (path, latest) else {
                return;
            };
            let mut on_disk = written;
            if let Some((layout, done)) = in_flight
                && done.await == Some(true)
            {
                on_disk = Some(layout);
            }
            if on_disk.as_ref() != Some(&latest) {
                write_layout_in_order(&path, &latest.to_json(), next_write());
            }
        }
    }

    /// The shown thread's panel as `ThreadPanels` keeps it.
    pub(super) fn shown_thread_panel(&self) -> conn_state::ThreadPanel {
        conn_state::ThreadPanel {
            tabs: self.right_panel_tabs.clone(),
            open: self.layout.right_panel_open,
            maximized: self.right_panel_maximized,
            terminal_open: self.terminal_drawer_open,
            width: Some(self.layout.right_panel_width),
        }
    }

    /// The environment part of the primary's panel owners: the id it reported last (saved with
    /// the layout, so it keys the user's panels from launch).
    pub(super) fn primary_panel_environment(&self) -> String {
        self.primary_environment
            .clone()
            .unwrap_or_else(|| UNKNOWN_PRIMARY.to_owned())
    }

    /// The primary server's config snapshot named its environment id. A reconfirmed id
    /// restores the shown panel binding. Another id is another server: its panels start fresh, and the old
    /// server's stay saved under its own id.
    pub(super) fn learn_primary_environment(&mut self, id: String, cx: &mut Context<'_, Self>) {
        let was_confirmed = std::mem::replace(&mut self.primary_confirmed, true);
        if self.primary_environment.as_deref() == Some(id.as_str()) {
            if !was_confirmed {
                self.sync_chat(cx);
            }
            return;
        }
        self.primary_environment = Some(id);
        // The shown thread's owner is now this environment's; its panel, if any, shows.
        self.sync_chat(cx);
        self.save_thread_panels(cx);
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn set_thread_panels_path_for_test(
        &mut self,
        path: PathBuf,
        cx: &mut Context<'_, Self>,
    ) {
        self.panel_saves.path = Some(path);
        self.restore_thread_panels(cx);
    }

    /// Saves to `path` from now on, starting with the tabs as they are.
    #[cfg(test)]
    pub(crate) fn save_thread_panels_as_for_test(
        &mut self,
        path: PathBuf,
        cx: &mut Context<'_, Self>,
    ) {
        self.panel_saves.path = Some(path);
        self.flush_thread_panels(cx);
    }

    /// Writes now instead of after the delay; `run_until_parked` finishes the write.
    #[cfg(test)]
    pub(crate) fn save_thread_panels_for_test(&mut self, cx: &mut Context<'_, Self>) {
        self.flush_thread_panels(cx);
    }

    #[cfg(test)]
    pub(crate) fn thread_panel_writes_for_test(&self) -> usize {
        self.panel_saves
            .writes
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) fn thread_panel_write_in_flight_for_test(&self) -> bool {
        self.panel_saves.in_flight.is_some()
    }

    /// What the server-config snapshot does when it names the primary's environment.
    #[cfg(test)]
    pub(crate) fn learn_primary_environment_for_test(
        &mut self,
        id: &str,
        cx: &mut Context<'_, Self>,
    ) {
        self.learn_primary_environment(id.to_owned(), cx);
    }

    /// What the primary connection dropping does: its identity needs confirming again.
    #[cfg(all(test, feature = "panel-database"))]
    pub(crate) fn primary_disconnected_for_test(&mut self, cx: &mut Context<'_, Self>) {
        self.apply_event_for_test(
            conn_client::ClientEvent::Status(conn_client::ConnectionStatus::Reconnecting {
                attempt: 1,
            }),
            cx,
        );
    }
}

/// Writes `json` with an atomic rename; `true` once it landed.
/// Each panels file's newest write so far.
static NEWEST_WRITE: Mutex<Option<HashMap<PathBuf, u64>>> = Mutex::new(None);
static WRITE_GENERATION: AtomicU64 = AtomicU64::new(0);

pub(super) fn next_write() -> u64 {
    WRITE_GENERATION.fetch_add(1, Ordering::AcqRel) + 1
}

/// Writes `json` unless a newer write of `path` landed already (a background write that runs
/// after a synchronous flush): `None` then, else whether it landed. Writes run one at a time,
/// so a flush returns after any write in flight.
pub(super) fn write_layout_in_order(path: &Path, json: &str, generation: u64) -> Option<bool> {
    let mut newest = NEWEST_WRITE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let newest = newest.get_or_insert_with(HashMap::new);
    if newest.get(path).is_some_and(|newest| *newest > generation) {
        return None;
    }
    newest.insert(path.to_owned(), generation);
    Some(write_layout(path, json))
}

fn write_layout(path: &Path, json: &str) -> bool {
    match conn_ui::prefs::write_private_file(path, json) {
        Ok(()) => true,
        Err(error) => {
            eprintln!("could not save {}: {error}", path.display());
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use conn_state::{RightPanelTab, SavedSurface, SavedThreadPanel};

    /// A tab as an older panels file saved it.
    fn legacy_tab(raw: &str) -> RightPanelTab {
        RightPanelTab::from_serialized_str(raw).expect("legacy tab decodes")
    }

    fn saved_with(tabs: Vec<SavedSurface>, active: Option<usize>) -> SavedThreadPanels {
        SavedThreadPanels {
            version: SavedThreadPanels::VERSION,
            primary_environment: None,
            threads: vec![SavedThreadPanel {
                owner: conn_state::PanelOwner::new("local", "t1"),
                open: true,
                maximized: false,
                terminal_open: false,
                width: None,
                tabs,
                active,
                shared: None,
                arrived: Vec::new(),
            }],
        }
    }

    #[test]
    fn normalize_retired_api_tab_rewrites_dedups_and_tracks_active() {
        let api_addon = RightPanelTab::Addon(crate::panels::addons::API_CLIENT_ADDON_ID.to_owned());
        let mut saved = saved_with(
            vec![
                SavedSurface::Panel {
                    tab: legacy_tab("api"),
                },
                SavedSurface::Panel {
                    tab: api_addon.clone(),
                },
                SavedSurface::Panel {
                    tab: legacy_tab("api"),
                },
                SavedSurface::Panel {
                    tab: RightPanelTab::Diff,
                },
            ],
            Some(3),
        );
        normalize_retired_panel_tabs(&mut saved);
        let thread = &saved.threads[0];
        assert_eq!(
            thread.tabs,
            vec![
                SavedSurface::Panel {
                    tab: api_addon.clone(),
                },
                SavedSurface::Panel {
                    tab: RightPanelTab::Diff,
                },
            ]
        );
        assert_eq!(thread.active, Some(1));

        // Active pointing at the duplicate legacy tab collapses onto the surviving add-on index.
        let mut saved_dup_active = saved_with(
            vec![
                SavedSurface::Panel {
                    tab: RightPanelTab::Diff,
                },
                SavedSurface::Panel { tab: api_addon },
                SavedSurface::Panel {
                    tab: legacy_tab("api"),
                },
            ],
            Some(2),
        );
        normalize_retired_panel_tabs(&mut saved_dup_active);
        assert_eq!(saved_dup_active.threads[0].tabs.len(), 2);
        assert_eq!(saved_dup_active.threads[0].active, Some(1));

        // Legacy MCP tab normalizes to `mcp-addon` and deduplicates against an existing entry.
        let mcp_addon = RightPanelTab::Addon(crate::panels::addons::MCP_ADDON_ID.to_owned());
        let mut saved_mcp = saved_with(
            vec![
                SavedSurface::Panel {
                    tab: legacy_tab("mcp"),
                },
                SavedSurface::Panel {
                    tab: mcp_addon.clone(),
                },
                SavedSurface::Panel {
                    tab: RightPanelTab::Files,
                },
            ],
            Some(2),
        );
        normalize_retired_panel_tabs(&mut saved_mcp);
        assert_eq!(
            saved_mcp.threads[0].tabs,
            vec![
                SavedSurface::Panel { tab: mcp_addon },
                SavedSurface::Panel {
                    tab: RightPanelTab::Files,
                },
            ]
        );
        assert_eq!(saved_mcp.threads[0].active, Some(1));

        // Legacy LinkedItems tab normalizes to `linked-items-addon` and deduplicates cleanly.
        let linked_addon =
            RightPanelTab::Addon(crate::panels::addons::LINKED_ITEMS_ADDON_ID.to_owned());
        let mut saved_linked = saved_with(
            vec![
                SavedSurface::Panel {
                    tab: legacy_tab("linked-items"),
                },
                SavedSurface::Panel {
                    tab: linked_addon.clone(),
                },
                SavedSurface::Panel {
                    tab: RightPanelTab::Files,
                },
            ],
            Some(2),
        );
        normalize_retired_panel_tabs(&mut saved_linked);
        assert_eq!(
            saved_linked.threads[0].tabs,
            vec![
                SavedSurface::Panel { tab: linked_addon },
                SavedSurface::Panel {
                    tab: RightPanelTab::Files,
                },
            ]
        );
        assert_eq!(saved_linked.threads[0].active, Some(1));

        // The retired Tasks surface, saved as `"tasks"` or `"addon:tasks-addon"`, is dropped.
        let mut saved_tasks = saved_with(
            vec![
                SavedSurface::Panel {
                    tab: legacy_tab("tasks"),
                },
                SavedSurface::Panel {
                    tab: legacy_tab("addon:tasks-addon"),
                },
                SavedSurface::Panel {
                    tab: RightPanelTab::Files,
                },
            ],
            Some(2),
        );
        normalize_retired_panel_tabs(&mut saved_tasks);
        assert_eq!(
            saved_tasks.threads[0].tabs,
            vec![SavedSurface::Panel {
                tab: RightPanelTab::Files,
            }]
        );
        assert_eq!(saved_tasks.threads[0].active, Some(0));

        // A thread that showed the retired Tasks tab shows the surviving tab before it.
        let mut saved_tasks_active = saved_with(
            vec![
                SavedSurface::Panel {
                    tab: RightPanelTab::Terminal,
                },
                SavedSurface::Panel {
                    tab: legacy_tab("tasks"),
                },
            ],
            Some(1),
        );
        normalize_retired_panel_tabs(&mut saved_tasks_active);
        assert_eq!(
            saved_tasks_active.threads[0].tabs,
            vec![SavedSurface::Panel {
                tab: RightPanelTab::Terminal,
            }]
        );
        assert_eq!(saved_tasks_active.threads[0].active, Some(0));

        // With no surviving tab before it, the first surviving tab after it.
        let mut saved_tasks_first = saved_with(
            vec![
                SavedSurface::Panel {
                    tab: legacy_tab("addon:tasks-addon"),
                },
                SavedSurface::Panel {
                    tab: RightPanelTab::Diff,
                },
                SavedSurface::Panel {
                    tab: RightPanelTab::Files,
                },
            ],
            Some(0),
        );
        normalize_retired_panel_tabs(&mut saved_tasks_first);
        assert_eq!(
            saved_tasks_first.threads[0].tabs,
            vec![
                SavedSurface::Panel {
                    tab: RightPanelTab::Diff,
                },
                SavedSurface::Panel {
                    tab: RightPanelTab::Files,
                },
            ]
        );
        assert_eq!(saved_tasks_first.threads[0].active, Some(0));

        // Between survivors, the one before it; duplicates collapse first.
        let mut saved_tasks_middle = saved_with(
            vec![
                SavedSurface::Panel {
                    tab: RightPanelTab::Files,
                },
                SavedSurface::Panel {
                    tab: RightPanelTab::Diff,
                },
                SavedSurface::Panel {
                    tab: RightPanelTab::Files,
                },
                SavedSurface::Panel {
                    tab: legacy_tab("tasks"),
                },
                SavedSurface::Panel {
                    tab: RightPanelTab::Terminal,
                },
            ],
            Some(3),
        );
        normalize_retired_panel_tabs(&mut saved_tasks_middle);
        assert_eq!(saved_tasks_middle.threads[0].tabs.len(), 3);
        assert_eq!(
            saved_tasks_middle.threads[0].tabs[saved_tasks_middle.threads[0]
                .active
                .expect("a surviving tab is shown")],
            SavedSurface::Panel {
                tab: RightPanelTab::Diff,
            }
        );

        // Only when no tab survives does the thread show none.
        let mut saved_tasks_only = saved_with(
            vec![
                SavedSurface::Panel {
                    tab: legacy_tab("tasks"),
                },
                SavedSurface::Panel {
                    tab: legacy_tab("addon:tasks-addon"),
                },
            ],
            Some(1),
        );
        normalize_retired_panel_tabs(&mut saved_tasks_only);
        assert!(saved_tasks_only.threads[0].tabs.is_empty());
        assert_eq!(saved_tasks_only.threads[0].active, None);

        // Every retired pull request tab joins Mission Control's.
        let mission_control = SavedSurface::Panel {
            tab: RightPanelTab::Addon(conn_state::MISSION_CONTROL_ADDON_ID.to_owned()),
        };
        let files = SavedSurface::Panel {
            tab: RightPanelTab::Files,
        };
        let retired = ["pull-requests", "addon:pull-request-addon", "pull-request"];
        let mut tabs: Vec<_> = retired
            .map(|raw| SavedSurface::Panel {
                tab: legacy_tab(raw),
            })
            .into();
        tabs.insert(1, files.clone());
        let mut saved_pr = saved_with(tabs, Some(3));
        normalize_retired_panel_tabs(&mut saved_pr);
        assert_eq!(saved_pr.threads[0].tabs, vec![mission_control, files]);
        assert_eq!(saved_pr.threads[0].active, Some(0));
    }

    #[test]
    fn retired_tabs_restore_as_one_canonical_addon_across_restarts() {
        for (legacy, id) in [
            ("api", crate::panels::addons::API_CLIENT_ADDON_ID),
            ("mcp", crate::panels::addons::MCP_ADDON_ID),
            ("linked-items", crate::panels::addons::LINKED_ITEMS_ADDON_ID),
            (
                "pull-requests",
                crate::panels::addons::MISSION_CONTROL_ADDON_ID,
            ),
        ] {
            let canonical = RightPanelTab::Addon(id.to_owned());
            // An older app saved the retired built-in string next to the add-on.
            let current = saved_with(
                vec![
                    SavedSurface::Panel {
                        tab: canonical.clone(),
                    },
                    SavedSurface::Panel {
                        tab: RightPanelTab::Files,
                    },
                    SavedSurface::Panel {
                        tab: canonical.clone(),
                    },
                ],
                Some(2),
            )
            .to_json();
            let addon_json = format!("\"addon:{id}\"");
            let legacy_json = current.replacen(&addon_json, &format!("\"{legacy}\""), 1);
            assert_ne!(
                legacy_json, current,
                "fixture names the legacy `{legacy}` tab"
            );

            let mut first = SavedThreadPanels::from_json(&legacy_json).expect("legacy file loads");
            normalize_retired_panel_tabs(&mut first);
            let expected = vec![
                SavedSurface::Panel {
                    tab: canonical.clone(),
                },
                SavedSurface::Panel {
                    tab: RightPanelTab::Files,
                },
            ];
            assert_eq!(first.threads[0].tabs, expected, "legacy `{legacy}`");
            assert_eq!(first.threads[0].active, Some(0));

            // The next restart reads what this one wrote: the same single add-on identity.
            let written = first.to_json();
            assert!(!written.contains(&format!("\"{legacy}\"")));
            let mut second = SavedThreadPanels::from_json(&written).expect("saved file loads");
            normalize_retired_panel_tabs(&mut second);
            assert_eq!(second, first);
        }
    }

    #[test]
    fn normalize_retired_panel_tabs_preserves_duplicate_browser_tabs() {
        let mut saved = saved_with(
            vec![
                SavedSurface::Browser { url: None },
                SavedSurface::Browser { url: None },
                SavedSurface::Browser {
                    url: Some("http://localhost:3000".into()),
                },
                SavedSurface::Browser {
                    url: Some("http://localhost:3000".into()),
                },
                SavedSurface::Panel {
                    tab: legacy_tab("api"),
                },
            ],
            Some(3),
        );
        normalize_retired_panel_tabs(&mut saved);
        let thread = &saved.threads[0];
        assert_eq!(
            thread.tabs,
            vec![
                SavedSurface::Browser { url: None },
                SavedSurface::Browser { url: None },
                SavedSurface::Browser {
                    url: Some("http://localhost:3000".into()),
                },
                SavedSurface::Browser {
                    url: Some("http://localhost:3000".into()),
                },
                SavedSurface::Panel {
                    tab: RightPanelTab::Addon(
                        crate::panels::addons::API_CLIENT_ADDON_ID.to_owned(),
                    ),
                },
            ]
        );
        assert_eq!(thread.active, Some(3));
    }
}
