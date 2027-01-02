//! The windows of panel groups that belong to no thread: opening them, what they get from the app
//! and ask of it, and their saved form.
//!
//! The groups are in [`PanelGroups`], and `panel_windows.json` beside `session_state.json` keeps
//! them on this Mac. A window the user closes is forgotten; quitting forgets none.
//!
//! An update hands the windows over with the main one ([`super::handover_flow`]): the outgoing app
//! names them ([`ConnMacApp::group_windows`]), and the new copy opens a concealed one for each
//! ([`ConnMacApp::match_group_windows`]) before it owns their file.

use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use conn_state::thread_tabs::{Destination, TabId};
use conn_state::{
    GroupWindowMode, MacSeed, PanelSurface, RightPanelTab, WindowGroup, WindowGroupId,
    WindowGroups, WindowPanelId,
};
use gpui_kit::{
    AnyElement, AnyWindowHandle, App, AppContext as _, Context, Entity, Pixels, Point, Task,
    TitlebarOptions, WeakEntity, Window, WindowBackgroundAppearance, WindowOptions, point, px,
    size,
};

use super::ConnMacApp;
use super::thread_panels::{next_write, write_layout_in_order};
use crate::handover::cutover::{HandoverPageBinding, PageOwner};
use crate::handover::{self, Foreground, Frame, GroupWindow, GroupWindows, ParkedPanels};
use crate::panels::addons::PanelAddon;
use crate::panels::header::{
    AddMenuWindows, HeaderWindows, NEW_WINDOW_ICON, OPEN_IN_NEW_WINDOW, WINDOW_ICON, WindowTarget,
    open_in_window_label,
};
use crate::panels::pages::window_panel_name;
use crate::panels::tab_menu::{MenuPlace, TabMenuItem, render_tab_menu};
use crate::panels::window::{
    MIN_SIZE_PX, PanelGroups, PanelWindow, PanelWindowEvent, TRAFFIC_LIGHT_PX, WindowBusy,
    WindowLinks, offered_in_window, window_view,
};
use crate::session_state::{
    SavedWindowBounds, SavedWindowMode, capture_window_bounds, place_on_displays,
};

/// The file the groups are saved in.
pub(crate) const PANEL_WINDOWS_FILE_NAME: &str = "panel_windows.json";
/// How long after the last change the groups are written.
const SAVE_DELAY: Duration = Duration::from_millis(350);
/// How long a failed write waits before it is tried again.
const RETRY_DELAY: Duration = Duration::from_secs(5);
/// The first window's size. Later ones have the size used last.
const FIRST_SIZE_PX: (f32, f32) = (1000.0, 720.0);
/// How far a new window stands from the one it opens over.
const OFFSET_PX: f32 = 28.0;
/// Most windows a tab's menu names.
const NAMED_WINDOWS: usize = 2;

/// A new panel, with the group whose window it is in.
pub(crate) struct OpenedPanel {
    pub(crate) group: WindowGroupId,
    pub(crate) panel: WindowPanelId,
}

struct OpenWindow {
    handle: AnyWindowHandle,
    view: Entity<PanelWindow>,
}

/// The app's side of the panel windows.
pub(super) struct PanelWindows {
    pub(super) groups: Entity<PanelGroups>,
    open: HashMap<WindowGroupId, OpenWindow>,
    /// The menu of a tab over the thread, and where it was opened.
    pub(super) tab_menu: Option<(TabId, Point<Pixels>)>,
    /// Where that menu is.
    menu_place: MenuPlace,
    path: Option<PathBuf>,
    /// The saved groups were read: until then nothing may be written over them.
    loaded: bool,
    /// The groups on disk.
    written: Option<String>,
    /// An agent has ids of a thread's tabs. They are good for as long as this Mac keeps its seed,
    /// so it is saved then, also without a group.
    seed_used: bool,
    scheduled: Option<Task<()>>,
    /// The size of the window used last.
    last_size: (f32, f32),
    /// In the new copy of an update: where the outgoing app's window of each group is.
    counterparts: HashMap<WindowGroupId, (i64, Frame)>,
    /// In the new copy of an update: the pages its windows take over.
    carried: Option<CarriedPages>,
    /// The carried pages whose panel no window has.
    #[cfg(test)]
    pub(super) released: Vec<u64>,
}

/// The outgoing app's pages, for the windows of the new copy.
#[derive(Clone)]
pub(super) struct CarriedPages {
    /// The browser host they are in.
    pub(super) host: Option<conn_web::ipc::ProcessIncarnation>,
    pub(super) bindings: Vec<HandoverPageBinding>,
    /// The profiles that are put away ([`GroupWindows::parked`]).
    pub(super) parked: Vec<ParkedPanels>,
    /// GO named them, or the old process went: the state files are final.
    pub(super) settled: bool,
}

impl CarriedPages {
    fn hand_to(
        &self,
        view: &mut PanelWindow,
        links: WindowLinks,
        cx: &mut Context<'_, PanelWindow>,
    ) {
        view.carry(
            links,
            self.host,
            &self.bindings,
            &self.parked,
            self.settled,
            cx,
        );
    }
}

/// A window of the app is in the Dock or full screen, so the app cannot hand over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct WindowAway;

/// How a group's window opens.
#[derive(Clone, Copy, Debug)]
enum Opening {
    /// In front, with the keyboard.
    Front,
    /// Without the keyboard.
    Behind,
    /// Concealed at a frame, under the outgoing app's window of that number.
    Under(i64, Frame),
}

impl PanelWindows {
    /// Reads nothing yet ([`ConnMacApp::load_panel_windows`]). `session` is where the session is
    /// saved.
    pub(super) fn new(session: Option<&PathBuf>, cx: &mut Context<'_, ConnMacApp>) -> Self {
        let groups = cx.new(|_| PanelGroups::new(WindowGroups::new(MacSeed::random())));
        cx.observe(&groups, |app, _, cx| app.panel_groups_changed(cx))
            .detach();
        Self {
            groups,
            open: HashMap::new(),
            tab_menu: None,
            menu_place: MenuPlace::default(),
            path: session.map(|path| path.with_file_name(PANEL_WINDOWS_FILE_NAME)),
            loaded: false,
            written: None,
            seed_used: false,
            scheduled: None,
            last_size: FIRST_SIZE_PX,
            counterparts: HashMap::new(),
            carried: None,
            #[cfg(test)]
            released: Vec::new(),
        }
    }
}

impl ConnMacApp {
    /// Whether a panel group is open in a window.
    pub(super) fn has_panel_windows(&self, cx: &App) -> bool {
        !self.panel_windows.groups.read(cx).get().groups().is_empty()
    }

    /// Reads the saved groups, once this process owns the app's state. A file that is broken or of
    /// another version is set aside, and there are no groups then.
    pub(super) fn load_panel_windows(&mut self, cx: &mut Context<'_, Self>) {
        if self.panel_windows.loaded || !handover::saves_allowed() {
            return;
        }
        self.panel_windows.loaded = true;
        let Some(path) = self.panel_windows.path.clone() else {
            return;
        };
        let Ok(bytes) = std::fs::read(&path) else {
            return;
        };
        let json = String::from_utf8_lossy(&bytes);
        let Some(groups) = WindowGroups::from_json(&json) else {
            let backup = path.with_extension("json.bak");
            if let Err(error) = std::fs::rename(&path, &backup) {
                log::warn!("could not set aside the unreadable panel windows file: {error}");
            }
            return;
        };
        self.panel_windows.written = Some(json.into_owned());
        self.panel_windows.groups.update(cx, |store, cx| {
            store.change(cx, |store| *store = groups);
        });
    }

    /// Opens the windows of the saved groups, the last used one on top, behind the main window's
    /// keyboard. Nothing happens in a copy that does not own the app yet. The new copy of an update
    /// has its windows already, keeps the keyboard where it is, and takes over the pages now.
    pub(super) fn restore_panel_windows(&mut self, cx: &mut Context<'_, Self>) {
        if !handover::exclusive() {
            return;
        }
        self.load_panel_windows(cx);
        let groups = self.panel_windows.groups.read(cx).get().groups();
        let open = &self.panel_windows.open;
        let ids: Vec<WindowGroupId> = groups
            .iter()
            .rev()
            .map(|group| group.id().clone())
            .filter(|id| !open.contains_key(id))
            .collect();
        let took_over = handover::is_incoming();
        if ids.is_empty() && !took_over {
            return;
        }
        let app = cx.weak_entity();
        // The main window is still being made, and this app is borrowed.
        cx.defer(move |cx| {
            for id in &ids {
                open_group_window(&app, id, None, Opening::Behind, cx);
            }
            if took_over {
                let _ = app.update(cx, |app, cx| app.mount_carried_pages(cx));
                return;
            }
            let main = app
                .read_with(cx, |app, _| app.preview_window)
                .ok()
                .flatten();
            if let Some(main) = main {
                let _ = main.update(cx, |_, window, _| window.activate_window());
            }
        });
    }

    /// Opens a new panel of `kind` in `target`, which comes to the front. The tab it was asked from
    /// stays as it is.
    pub(crate) fn open_in_window(
        &mut self,
        kind: RightPanelTab,
        target: &WindowTarget,
        cx: &mut Context<'_, Self>,
    ) {
        self.right_panel_add_menu_open = false;
        self.panel_windows.tab_menu = None;
        cx.notify();
        let (app, target) = (cx.weak_entity(), target.clone());
        cx.defer(move |cx| {
            if let Err(why) = open_panel(&app, &kind, None, &target, true, cx) {
                log::warn!("did not open a panel in a window: {why}");
            }
        });
    }

    /// The window of group `id`, while it is open.
    pub(super) fn panel_window(
        &self,
        id: &WindowGroupId,
    ) -> Option<(AnyWindowHandle, Entity<PanelWindow>)> {
        let open = self.panel_windows.open.get(id)?;
        Some((open.handle, open.view.clone()))
    }

    /// Agents have ids made with this Mac's seed now.
    pub(super) fn keep_panel_seed(&mut self, cx: &mut Context<'_, Self>) {
        if !std::mem::replace(&mut self.panel_windows.seed_used, true)
            && self.panel_windows.written.is_none()
        {
            self.save_panel_windows_after(SAVE_DELAY, cx);
        }
    }

    fn window_links(&mut self) -> WindowLinks {
        WindowLinks {
            tokens: self.tokens.clone(),
            addons: std::sync::Arc::clone(&self.panel_addons),
            scope: self.tab_sync.page_scope(),
            connection: self.connection.clone(),
            fleet: self.device_fleet(None),
            orbit_tasks: std::sync::Arc::clone(&self.orbit_tasks),
        }
    }

    /// Hands a change to every panel window at once.
    pub(super) fn update_panel_windows(
        &self,
        cx: &mut Context<'_, Self>,
        update: impl Fn(&mut PanelWindow, &mut Context<'_, PanelWindow>),
    ) {
        for open in self.panel_windows.open.values() {
            open.view.update(cx, |view, cx| update(view, cx));
        }
    }

    /// Does what a page of a panel window asked for. `window` is the main one.
    fn panel_window_asked(
        &mut self,
        event: &PanelWindowEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        match event {
            PanelWindowEvent::StartOrchestratorThread(prompt) => {
                self.start_orchestrator_thread(prompt.clone(), Some(window), cx);
                window.activate_window();
            }
            PanelWindowEvent::OpenTaskAgent {
                environment_id,
                thread_id,
            } => {
                self.open_remote_child(environment_id, thread_id, cx);
                window.activate_window();
            }
            PanelWindowEvent::RefreshVirtualMachines => self.refresh_devices(cx),
            PanelWindowEvent::RetryPanelRegistration => self.retry_panel_registration(cx),
        }
    }

    /// A group opened, closed or changed.
    fn panel_groups_changed(&mut self, cx: &mut Context<'_, Self>) {
        let groups = self.panel_windows.groups.read(cx).get();
        self.panel_windows
            .open
            .retain(|id, _| groups.group(id).is_some());
        if let Some(last) = groups.groups().first().and_then(WindowGroup::window)
            && last.mode == GroupWindowMode::Windowed
        {
            self.panel_windows.last_size = (last.width, last.height);
        }
        self.save_panel_windows_after(SAVE_DELAY, cx);
        // The thread's menus name these windows.
        cx.notify();
    }

    // Saving.

    fn save_panel_windows_after(&mut self, delay: Duration, cx: &mut Context<'_, Self>) {
        if self.panel_windows.path.is_none()
            || !self.panel_windows.loaded
            || self.session_saves.quitting
            || !handover::saves_allowed()
        {
            return;
        }
        self.panel_windows.scheduled = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let _ = this.update(cx, |app, cx| app.write_panel_windows(cx));
        }));
    }

    fn write_panel_windows(&mut self, cx: &mut Context<'_, Self>) {
        self.panel_windows.scheduled = None;
        let Some(path) = self.panel_windows.path.clone() else {
            return;
        };
        if self.session_saves.quitting || !handover::saves_allowed() {
            return;
        }
        let json = self.panel_windows.groups.read(cx).get().to_json();
        if self.panel_windows.written.as_ref() == Some(&json) {
            return;
        }
        let generation = next_write();
        let write = cx.background_executor().spawn({
            let json = json.clone();
            async move { write_layout_in_order(&path, &json, generation) }
        });
        cx.spawn(async move |this, cx| {
            let landed = write.await;
            let _ = this.update(cx, |app, cx| match landed {
                Some(true) => app.panel_windows.written = Some(json),
                Some(false) => app.save_panel_windows_after(RETRY_DELAY, cx),
                None => {}
            });
        })
        .detach();
    }

    /// Writes the groups now, with where their windows and pages are. Whether they are on disk.
    pub(super) fn flush_panel_windows_now(&mut self, cx: &mut Context<'_, Self>) -> bool {
        self.panel_windows.scheduled = None;
        let Some(path) = self
            .panel_windows
            .path
            .clone()
            .filter(|_| self.panel_windows.loaded && handover::saves_allowed())
        else {
            return true;
        };
        self.note_panel_places(cx);
        let json = self.panel_windows.groups.read(cx).get().to_json();
        if self.panel_windows.written.is_none()
            && !self.panel_windows.seed_used
            && self.panel_windows.groups.read(cx).get().groups().is_empty()
        {
            // Nothing was ever saved, and there is nothing to save.
            return true;
        }
        // Also when it is unchanged: a write in flight can hold something else, or fail.
        let landed = write_layout_in_order(&path, &json, next_write()).unwrap_or(true);
        if landed {
            self.panel_windows.written = Some(json);
        }
        landed
    }

    fn note_panel_places(&self, cx: &mut App) {
        for open in self.panel_windows.open.values() {
            let view = open.view.clone();
            let _ = open.handle.update(cx, |_, window, cx| {
                view.update(cx, |view, cx| view.note_places(window, cx));
            });
        }
    }

    // An update, in the outgoing app.

    /// The groups and where their windows are now, for the new copy; `None` when there is none.
    ///
    /// # Errors
    ///
    /// [`WindowAway`] when one of the windows cannot hand over ([`handover::can_hand_over`]).
    pub(super) fn group_windows(&self, cx: &mut App) -> Result<Option<GroupWindows>, WindowAway> {
        let groups = self.panel_windows.groups.read(cx).get().clone();
        if groups.groups().is_empty() {
            return Ok(None);
        }
        let mut windows = Vec::new();
        let mut key = None;
        for group in groups.groups() {
            let Some(open) = self.panel_windows.open.get(group.id()) else {
                continue;
            };
            let seen = open.handle.update(cx, |_, window, _| {
                (handover::outgoing_spot(window), window.is_window_active())
            });
            let Ok((Some((below, frame)), active)) = seen else {
                return Err(WindowAway);
            };
            if active {
                key = Some(group.id().clone());
            }
            windows.push(GroupWindow {
                group: group.id().clone(),
                below,
                frame,
            });
        }
        let mut parked: Vec<ParkedPanels> = Vec::new();
        for open in self.panel_windows.open.values() {
            for more in open.view.read(cx).parked_panels() {
                match parked.iter_mut().find(|parked| parked.scope == more.scope) {
                    // Every window has the same registrations of a profile.
                    Some(parked) => parked.places.extend(more.places),
                    None => parked.push(more),
                }
            }
        }
        Ok(Some(GroupWindows {
            groups,
            windows,
            parked,
            key,
        }))
    }

    /// Whether the main window and every panel window can hand over.
    pub(super) fn windows_can_hand_over(&self, main: &Window, cx: &mut App) -> bool {
        handover::outgoing_spot(main).is_some() && self.group_windows(cx).is_ok()
    }

    /// Every page of every panel window, by its panel, after noting where windows and pages are.
    pub(super) fn window_pages(
        &self,
        cx: &mut App,
    ) -> Vec<(
        HandoverPageBinding,
        conn_panel_browser::handover_observer::HandoverPage,
    )> {
        self.note_panel_places(cx);
        let groups = self.panel_windows.groups.read(cx).get().groups();
        let ids: Vec<WindowGroupId> = groups.iter().map(|group| group.id().clone()).collect();
        let mut pages = Vec::new();
        for open in ids.iter().filter_map(|id| self.panel_windows.open.get(id)) {
            let view = open.view.clone();
            let of_window = open
                .handle
                .update(cx, |_, window, cx| view.read(cx).handover_pages(window, cx));
            pages.extend(of_window.unwrap_or_default());
        }
        pages
    }

    /// How many pages in the browser host the panel windows hold.
    pub(super) fn window_page_count(&self, cx: &App) -> usize {
        let open = self.panel_windows.open.values();
        open.map(|open| open.view.read(cx).live_pages(cx)).sum()
    }

    /// What the panel windows hold that an update by itself would cut off.
    pub(super) fn panel_windows_busy(&self, cx: &App) -> Vec<WindowBusy> {
        let open = self.panel_windows.open.values();
        open.map(|open| open.view.read(cx).busy(cx)).collect()
    }

    /// The group whose window has the keyboard now.
    pub(super) fn key_group(&self, cx: &mut App) -> Option<WindowGroupId> {
        self.panel_windows.open.iter().find_map(|(id, open)| {
            let active = open
                .handle
                .update(cx, |_, window, _| window.is_window_active());
            active.unwrap_or(false).then(|| id.clone())
        })
    }

    fn window_of(&self, group: Option<&WindowGroupId>) -> Option<AnyWindowHandle> {
        Some(self.panel_windows.open.get(group?)?.handle)
    }

    /// The front app and Space, as the window with the keyboard sees them: that of `group`, else
    /// the main one.
    pub(super) fn foreground_at(
        &self,
        group: Option<&WindowGroupId>,
        main: &Window,
        cx: &mut App,
    ) -> Foreground {
        self.window_of(group)
            .and_then(|window| {
                window
                    .update(cx, |_, window, _| handover::foreground(window))
                    .ok()
            })
            .unwrap_or_else(|| handover::foreground(main))
    }

    /// Asks for this app to be active with the window of `group` (else the main one) in front.
    pub(super) fn activate_at(&self, group: Option<&WindowGroupId>, main: &Window, cx: &mut App) {
        let asked = self.window_of(group).is_some_and(|window| {
            window
                .update(cx, |_, window, _| handover::activate(window))
                .is_ok()
        });
        if !asked {
            handover::activate(main);
        }
    }

    // An update, in the new copy.

    /// Shows exactly the groups the outgoing app has now, each in a window of its own: opens a
    /// concealed one under every counterpart that has none yet, closes those whose group is gone,
    /// and tells each which pages it takes over. Windows change after the current update.
    pub(super) fn match_group_windows(
        &mut self,
        now: Option<&GroupWindows>,
        pages: CarriedPages,
        cx: &mut Context<'_, Self>,
    ) {
        let groups = match now {
            Some(now) => now.groups.clone(),
            // None were open. This Mac keeps its seed.
            None => WindowGroups::new(
                self.saved_groups()
                    .map_or_else(MacSeed::random, |saved| saved.seed().clone()),
            ),
        };
        let windows = now.map(|now| now.windows.clone()).unwrap_or_default();
        self.panel_windows.loaded = pages.settled;
        self.panel_windows.carried = Some(pages);
        self.panel_windows.counterparts = windows
            .iter()
            .map(|window| (window.group.clone(), (window.below, window.frame)))
            .collect();
        self.close_windows(|id| groups.group(id).is_none(), cx);
        self.panel_windows.groups.update(cx, |store, cx| {
            store.change(cx, |store| *store = groups);
        });
        let app = cx.weak_entity();
        // The main window may be borrowed, and this app is.
        cx.defer(move |cx| {
            // From the back, so a window that opens has those under it.
            for window in windows.iter().rev() {
                let open = app
                    .read_with(cx, |app, _| {
                        app.panel_windows.open.contains_key(&window.group)
                    })
                    .unwrap_or(true);
                if !open {
                    let under = Opening::Under(window.below, window.frame);
                    open_group_window(&app, &window.group, None, under, cx);
                }
            }
            let _ = app.update(cx, |app, cx| app.hand_out_carried_pages(cx));
        });
    }

    fn saved_groups(&self) -> Option<WindowGroups> {
        let json = std::fs::read_to_string(self.panel_windows.path.as_ref()?).ok()?;
        WindowGroups::from_json(&json)
    }

    /// Closes the windows of the groups `gone` names, without forgetting a group.
    fn close_windows(&mut self, gone: impl Fn(&WindowGroupId) -> bool, cx: &mut Context<'_, Self>) {
        let open = &mut self.panel_windows.open;
        let closing: Vec<OpenWindow> = open.extract_if(|id, _| gone(id)).map(|(_, w)| w).collect();
        cx.defer(move |cx| {
            for window in closing {
                let _ = window
                    .handle
                    .update(cx, |_, window, _| window.remove_window());
            }
        });
    }

    fn hand_out_carried_pages(&mut self, cx: &mut Context<'_, Self>) {
        let Some(pages) = self.panel_windows.carried.clone() else {
            return;
        };
        let links = self.window_links();
        self.update_panel_windows(cx, |view, cx| pages.hand_to(view, links.clone(), cx));
    }

    /// Paints the Observer frame of `page` in the window that takes it over.
    pub(super) fn paint_in_window(
        &self,
        page: u64,
        image: &std::sync::Arc<gpui_kit::RenderImage>,
        cx: &mut Context<'_, Self>,
    ) {
        self.update_panel_windows(cx, |view, cx| {
            view.set_observer_frame(page, std::sync::Arc::clone(image), cx);
        });
    }

    /// Whether a window shows an Observer frame of `page` for `panel`.
    pub(super) fn window_paints(
        &self,
        panel: &conn_state::WindowPanelId,
        page: u64,
        cx: &App,
    ) -> bool {
        let mut open = self.panel_windows.open.values();
        open.any(|open| open.view.read(cx).paints(panel, page))
    }

    /// Calls `place` with each window, its counterpart's number and its frame.
    fn place_group_windows(
        &self,
        cx: &mut App,
        mut place: impl FnMut(&WindowGroupId, &Entity<PanelWindow>, i64, Frame, &mut Window, &mut App),
    ) {
        for (id, open) in &self.panel_windows.open {
            if let Some((below, frame)) = self.panel_windows.counterparts.get(id).copied() {
                let _ = open.handle.update(cx, |_, window, cx| {
                    place(id, &open.view, below, frame, window, cx);
                });
            }
        }
    }

    /// Shows each window under its counterpart, for READY.
    pub(super) fn show_group_windows_under(&self, cx: &mut App) {
        self.place_group_windows(cx, |_, _, below, _, window, _| {
            handover::show_under(window, below);
        });
    }

    /// Conceals each window at its counterpart's frame again, before this app shows in the Dock.
    pub(super) fn conceal_group_windows(&self, cx: &mut App) {
        self.place_group_windows(cx, |_, _, below, frame, window, _| {
            handover::conceal(window, frame, below);
        });
    }

    /// GO came: each window takes its counterpart's place, right under it so the order of all
    /// windows stays, and its page has the window's keyboard as it had. Only the window of `key`
    /// becomes active.
    pub(super) fn reveal_group_windows(&self, key: Option<&WindowGroupId>, cx: &mut App) {
        self.place_group_windows(cx, |id, view, below, frame, window, cx| {
            handover::show_under(window, below);
            handover::take_over(window, Some(frame), key == Some(id));
            view.update(cx, |view, cx| {
                view.follow_bar(window, cx);
                view.focus_carried(window, cx);
            });
            // GPUI stopped drawing it while the old window covered it.
            window.refresh();
        });
    }

    /// The outgoing app died before GO: its file says which groups there are, and where. The
    /// windows that stood under the old ones go; [`Self::restore_panel_windows`] opens the saved
    /// ones, which still take over `pages`.
    pub(super) fn leave_windows_to_the_file(
        &mut self,
        pages: CarriedPages,
        cx: &mut Context<'_, Self>,
    ) {
        self.close_windows(|_| true, cx);
        self.panel_windows.loaded = false;
        self.panel_windows.written = None;
        self.panel_windows.counterparts.clear();
        self.panel_windows.carried = Some(pages);
        self.panel_windows.groups.update(cx, |store, cx| {
            store.change(cx, |store| *store = WindowGroups::new(MacSeed::random()));
        });
    }

    /// The groups are this copy's to save now, as GO named them.
    pub(super) fn save_handed_over_groups(&mut self, cx: &mut Context<'_, Self>) {
        self.save_panel_windows_after(SAVE_DELAY, cx);
    }

    /// The old process is gone: every window takes over its pages. A page whose panel no window
    /// has is let go: it shows nowhere else.
    fn mount_carried_pages(&mut self, cx: &mut Context<'_, Self>) {
        if let Some(pages) = &self.panel_windows.carried {
            // Of every page, one of a thread's panel included.
            let typed = pages.bindings.iter().filter(|binding| binding.typed);
            conn_panel_browser::handover_queue::note_text(typed.map(|binding| binding.page));
        }
        self.hand_out_carried_pages(cx);
        let Some(pages) = self.panel_windows.carried.take() else {
            return;
        };
        self.panel_windows.counterparts.clear();
        let groups = self.panel_windows.groups.read(cx).get();
        for binding in &pages.bindings {
            if let PageOwner::WindowPanel { panel, .. } = &binding.owner
                && groups.group_of(panel).is_none()
            {
                handover::note(format_args!("page released page={}", binding.page));
                conn_panel_browser::handover_observer::release_promoted_view(
                    conn_panel_browser::handover_observer::PageId(binding.page),
                );
                #[cfg(test)]
                self.panel_windows.released.push(binding.page);
            }
        }
        for open in self.panel_windows.open.values() {
            let view = open.view.clone();
            let _ = open.handle.update(cx, |_, window, cx| {
                view.update(cx, |view, cx| view.mount_carried(window, cx));
            });
        }
    }

    // What the thread offers.

    /// The windows used last, the last one first, with the panel that shows in each and how many
    /// more it has.
    fn named_panel_windows(&self, cx: &App) -> Vec<(WindowGroupId, String, usize)> {
        let groups = self.panel_windows.groups.read(cx).get();
        groups
            .groups()
            .iter()
            .filter_map(|group| {
                let open = self.panel_windows.open.get(group.id())?;
                let (name, more) = open.view.read(cx).shown_title(cx)?;
                Some((group.id().clone(), name, more))
            })
            .take(NAMED_WINDOWS)
            .collect()
    }

    /// What the thread's strip and its "+" menu open in windows.
    pub(super) fn header_windows(&self, cx: &mut Context<'_, Self>) -> HeaderWindows {
        let (tab_menu, open) = (cx.entity(), cx.entity());
        let last = self.named_panel_windows(cx).into_iter().next();
        HeaderWindows {
            on_tab_menu: Rc::new(move |tab, at, _, cx| {
                tab_menu.update(cx, |app, cx| {
                    app.right_panel_add_menu_open = false;
                    app.panel_route_menu_open = false;
                    app.panel_windows.tab_menu = Some((tab, at));
                    cx.notify();
                });
            }),
            add_menu: AddMenuWindows {
                last: last.map(|(id, name, _)| (id, name.into())),
                on_open: Rc::new(move |kind, target, _, cx| {
                    open.update(cx, |app, cx| app.open_in_window(kind, &target, cx));
                }),
            },
        }
    }

    /// Closes the menu of a tab over the thread. Whether one was open.
    pub(super) fn dismiss_panel_tab_menu(&mut self, cx: &mut Context<'_, Self>) -> bool {
        let open = self.panel_windows.tab_menu.take().is_some();
        if open {
            cx.notify();
        }
        open
    }

    /// The menu of a tab over the thread, while it is open.
    pub(super) fn render_panel_tab_menu(&self, cx: &mut Context<'_, Self>) -> Option<AnyElement> {
        let (tab, at) = self.panel_windows.tab_menu.clone()?;
        let surface = self.right_panel_tabs.surface(&tab)?;
        let app = cx.entity();
        let mut items = Vec::new();
        let kind = match surface {
            PanelSurface::Browser(_) => Some(RightPanelTab::Browser),
            PanelSurface::Kind(kind) => Some(kind.clone()),
            PanelSurface::File(_) | PanelSurface::OrbitDocument(_) => None,
        };
        if let Some(kind) = kind.filter(|kind| offered_in_window(kind, &self.panel_addons)) {
            let open = |target: WindowTarget| -> Rc<dyn Fn(&mut Window, &mut App)> {
                let (app, kind) = (app.clone(), kind.clone());
                Rc::new(move |_, cx| {
                    app.update(cx, |app, cx| app.open_in_window(kind.clone(), &target, cx));
                })
            };
            items.push(TabMenuItem {
                id: "new-window".into(),
                label: OPEN_IN_NEW_WINDOW.into(),
                note: None,
                icon: NEW_WINDOW_ICON,
                separator_before: false,
                on_press: open(WindowTarget::New),
            });
            for (place, (id, name, more)) in self.named_panel_windows(cx).into_iter().enumerate() {
                items.push(TabMenuItem {
                    id: format!("window-{place}").into(),
                    label: open_in_window_label(&name).into(),
                    note: (more > 0).then(|| format!("+{more}").into()),
                    icon: WINDOW_ICON,
                    separator_before: false,
                    on_press: open(WindowTarget::Group(id)),
                });
            }
        }
        items.push(TabMenuItem {
            id: "close".into(),
            label: "Close tab".into(),
            note: None,
            icon: "superhero/close.svg",
            separator_before: !items.is_empty(),
            on_press: {
                let app = app.clone();
                Rc::new(move |_, cx| app.update(cx, |app, cx| app.close_open_tab(&tab, cx)))
            },
        });
        let place = &self.panel_windows.menu_place;
        Some(render_tab_menu(
            items,
            at,
            &self.tokens,
            place,
            move |_, cx| {
                app.update(cx, |app, cx| app.dismiss_panel_tab_menu(cx));
            },
        ))
    }

    /// For the root, while that menu is open: a press beside it closes it.
    pub(super) fn render_panel_tab_menu_closer(
        &self,
        cx: &mut Context<'_, Self>,
    ) -> Option<AnyElement> {
        self.panel_windows.tab_menu.as_ref()?;
        let app = cx.weak_entity();
        let place = &self.panel_windows.menu_place;
        Some(place.closed_by_press_beside(move |cx| {
            let _ = app.update(cx, |app, cx| app.dismiss_panel_tab_menu(cx));
        }))
    }

    #[cfg(test)]
    pub(crate) fn panel_groups_for_test(&self) -> Entity<PanelGroups> {
        self.panel_windows.groups.clone()
    }

    #[cfg(test)]
    pub(crate) fn panel_window_for_test(
        &self,
        id: &WindowGroupId,
    ) -> Option<(AnyWindowHandle, Entity<PanelWindow>)> {
        self.panel_window(id)
    }

    #[cfg(test)]
    pub(crate) fn open_panel_windows_for_test(&self) -> usize {
        self.panel_windows.open.len()
    }
}

/// Opens a new panel of `kind` in `target` and brings its window to the front, for the menus and for
/// agents. It becomes the active window only with `keyboard`. `address` is a Browser's. The error
/// says why nothing opened: no window is left without a panel then.
pub(crate) fn open_panel(
    app: &WeakEntity<ConnMacApp>,
    kind: &RightPanelTab,
    address: Option<&str>,
    target: &WindowTarget,
    keyboard: bool,
    cx: &mut App,
) -> Result<OpenedPanel, String> {
    let closed = |_| "Conn window closed.".to_owned();
    app.update(cx, |app, cx| {
        if !handover::exclusive() {
            return Err(conn_panel_browser::agent_calls::DRAINING_MESSAGE.to_owned());
        }
        app.load_panel_windows(cx);
        if offered_in_window(kind, &app.panel_addons) {
            Ok(())
        } else {
            Err(refused_in_window(kind, &app.panel_addons))
        }
    })
    .map_err(closed)??;
    let opened = match target {
        WindowTarget::Group(id) => {
            let window = app.read_with(cx, |app, _| app.panel_window(id));
            let (handle, view) = window
                .map_err(closed)?
                .ok_or_else(|| "That window is closed.".to_owned())?;
            let panel = handle
                .update(cx, |_, window, cx| {
                    view.update(cx, |view, cx| view.add(kind.clone(), address, window, cx))
                })
                .map_err(closed)?;
            OpenedPanel {
                group: id.clone(),
                panel: panel.map_err(|_| "That window is closed.".to_owned())?,
            }
        }
        WindowTarget::New => {
            let opened = app.update(cx, |app, cx| {
                app.panel_windows.groups.update(cx, |store, cx| {
                    store.change(cx, |groups| {
                        let place = address.and_then(Destination::url);
                        groups
                            .open_group(kind.clone(), place)
                            .map(|group| OpenedPanel {
                                group: group.id().clone(),
                                panel: group.active().id().clone(),
                            })
                    })
                })
            });
            let opened = opened
                .map_err(closed)?
                .map_err(|_| "This panel cannot be in a window of its own.".to_owned())?;
            let address = address.map(|address| (opened.panel.clone(), address.to_owned()));
            let opening = if keyboard {
                Opening::Front
            } else {
                Opening::Behind
            };
            if !open_group_window(app, &opened.group, address, opening, cx) {
                let _ = app.update(cx, |app, cx| {
                    app.panel_windows.groups.update(cx, |store, cx| {
                        store.change(cx, |groups| groups.close(&opened.panel));
                    });
                });
                return Err("macOS did not open the window.".to_owned());
            }
            opened
        }
    };
    let window = app.read_with(cx, |app, _| app.panel_window(&opened.group));
    if let Ok(Some((handle, _))) = window {
        bring_to_front(handle, keyboard, cx);
    }
    Ok(opened)
}

/// Puts a window in front, as the active one only with `keyboard`.
pub(super) fn bring_to_front(handle: AnyWindowHandle, keyboard: bool, cx: &mut App) {
    let _ = handle.update(cx, |_, window, _| {
        crate::window_buttons::order_front(window);
        if keyboard {
            window.activate_window();
        }
    });
}

/// Why no window can have a panel of `kind`, which is not [`offered_in_window`].
fn refused_in_window(kind: &RightPanelTab, addons: &[PanelAddon]) -> String {
    let name = window_panel_name(kind, addons);
    let addon = kind.addon_id().map(|id| {
        let registered = addons.iter().find(|addon| addon.manifest.id == id);
        (id, registered)
    });
    match addon {
        _ if !conn_state::opens_in_window(kind) => {
            format!("{name} belongs to a thread, so it cannot be in a window of its own.")
        }
        Some((id, None)) => format!("Add-on panel '{id}' is not installed."),
        Some((_, Some(addon))) if addon.is_hidden() || addon.is_unregistered() => addon
            .unavailable_reason()
            .unwrap_or_else(|| format!("{name} is turned off.")),
        Some((_, Some(addon))) if addon.manifest.needs_project => {
            format!("Add-on panel '{name}' requires a project thread, so it cannot be in a window.")
        }
        _ => format!("{name} is not enabled in this build."),
    }
}

/// Opens the window of group `id`: where it was, or over the last used one, else over the main
/// window. `opened` is the address of the browser tab it opens for. A window that does not open
/// leaves its group, and the others, as they are. Whether it opened.
fn open_group_window(
    app: &WeakEntity<ConnMacApp>,
    id: &WindowGroupId,
    opened: Option<(WindowPanelId, String)>,
    opening: Opening,
    cx: &mut App,
) -> bool {
    let focus = matches!(opening, Opening::Front);
    let read = app.update(cx, |app, cx| {
        let links = app.window_links();
        let groups = app.panel_windows.groups.read(cx).get();
        let group = groups.group(id)?;
        let below = groups
            .groups()
            .iter()
            .filter(|group| group.id() != id)
            .find_map(WindowGroup::window)
            .map(SavedWindowBounds::from_group);
        Some((
            app.panel_windows.groups.clone(),
            links,
            app.preview_window,
            group.window().map(SavedWindowBounds::from_group),
            below,
            app.panel_windows.last_size,
            app.panel_windows.carried.clone(),
        ))
    });
    let Ok(Some((groups, links, Some(main), saved, below, last_size, carried))) = read else {
        return false;
    };
    let bounds = saved.or_else(|| {
        let below = below.or_else(|| {
            main.update(cx, |_, window, cx| capture_window_bounds(window, cx))
                .ok()
        })?;
        Some(SavedWindowBounds {
            mode: SavedWindowMode::Windowed,
            x: below.x + OFFSET_PX,
            y: below.y + OFFSET_PX,
            width: last_size.0,
            height: last_size.1,
            display_uuid: below.display_uuid,
        })
    });
    let placed =
        bounds.and_then(|bounds| place_on_displays(&bounds, MIN_SIZE_PX.0, MIN_SIZE_PX.1, cx));
    let (window_bounds, display_id) = placed.unzip();
    let addresses = opened.into_iter().collect();
    let opened = gpui_kit::open_window(
        WindowOptions {
            window_bounds,
            display_id: display_id.flatten(),
            titlebar: Some(TitlebarOptions {
                title: Some("Conn".into()),
                appears_transparent: true,
                traffic_light_position: Some(point(px(TRAFFIC_LIGHT_PX.0), px(TRAFFIC_LIGHT_PX.1))),
            }),
            // As the main window: `vibrancy.rs` puts the material behind it.
            window_background: WindowBackgroundAppearance::Transparent,
            app_owns_titlebar_drag: true,
            window_min_size: Some(size(px(MIN_SIZE_PX.0), px(MIN_SIZE_PX.1))),
            app_id: Some("conn".into()),
            focus,
            show: !matches!(opening, Opening::Under(..)),
            ..WindowOptions::default()
        },
        cx,
        |window, cx| {
            if let Opening::Under(below, frame) = opening {
                handover::conceal(window, frame, below);
            }
            cx.new(|cx| {
                let mut view =
                    PanelWindow::new(id.clone(), groups, links.clone(), addresses, window, cx);
                // Before it draws, which makes the page of the panel it shows.
                if let Some(pages) = carried {
                    pages.hand_to(&mut view, links, cx);
                }
                view
            })
        },
    );
    let (handle, view) = match opened {
        Ok(opened) => opened,
        Err(error) => {
            log::warn!("could not open a panel window: {error}");
            return false;
        }
    };
    main.update(cx, |_, window, cx| {
        app.update(cx, |app, cx| {
            cx.subscribe_in(&view, window, |app, _, event, window, cx| {
                app.panel_window_asked(event, window, cx);
            })
            .detach();
            app.panel_windows
                .open
                .insert(id.clone(), OpenWindow { handle, view });
            cx.notify();
        })
        .is_ok()
    })
    .unwrap_or_default()
}

/// `CloseWindow` (`⌘W`): the shown panel of a panel window, or, in the main window, all of Conn.
pub(crate) fn close_front_window(cx: &mut App) {
    let Some(handle) = cx.active_window() else {
        return;
    };
    match window_view(handle, cx) {
        Some(view) => {
            let _ = handle.update(cx, |_, window, cx| {
                view.update(cx, |view, cx| view.close_active(window, cx));
            });
        }
        None => {
            #[cfg(test)]
            QUITS.with(|quits| quits.set(quits.get() + 1));
            cx.quit();
        }
    }
}

#[cfg(test)]
std::thread_local! {
    /// How often [`close_front_window`] quit: the test platform goes on.
    pub(crate) static QUITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// `ToggleSidebar` (`⌘B`) in a panel window hides its bar. The main window takes it before.
pub(crate) fn toggle_front_bar(cx: &mut App) {
    if let Some(handle) = cx.active_window()
        && let Some(view) = window_view(handle, cx)
    {
        let _ = handle.update(cx, |_, window, cx| {
            view.update(cx, |view, cx| view.toggle_bar(window, cx));
        });
    }
}
