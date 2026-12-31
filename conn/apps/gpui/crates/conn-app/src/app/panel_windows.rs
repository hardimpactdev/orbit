//! The windows of panel groups that belong to no thread: opening them, what they get from the app
//! and ask of it, and their saved form.
//!
//! The groups are in [`PanelGroups`], and `panel_windows.json` beside `session_state.json` keeps
//! them on this Mac. A window the user closes is forgotten; quitting forgets none.

use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use conn_state::thread_tabs::TabId;
use conn_state::{
    GroupWindowMode, MacSeed, PanelSurface, RightPanelTab, WindowGroup, WindowGroupId, WindowGroups,
};
use gpui_kit::{
    AnyElement, AnyWindowHandle, App, AppContext as _, Context, Entity, Pixels, Point, Task,
    TitlebarOptions, WeakEntity, Window, WindowBackgroundAppearance, WindowOptions, point, px,
    size,
};

use super::ConnMacApp;
use super::thread_panels::{next_write, write_layout_in_order};
use crate::panels::header::{
    AddMenuWindows, HeaderWindows, NEW_WINDOW_ICON, OPEN_IN_NEW_WINDOW, WINDOW_ICON, WindowTarget,
    open_in_window_label,
};
use crate::panels::tab_menu::{MenuPlace, TabMenuItem, render_tab_menu};
use crate::panels::window::{
    MIN_SIZE_PX, PanelGroups, PanelWindow, PanelWindowEvent, TRAFFIC_LIGHT_PX, WindowLinks,
    offered_in_window, window_view,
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
    scheduled: Option<Task<()>>,
    /// The size of the window used last.
    last_size: (f32, f32),
    /// Whether there was a group at the last look, which decides whether an update can hand over.
    had_groups: bool,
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
            scheduled: None,
            last_size: FIRST_SIZE_PX,
            had_groups: false,
        }
    }
}

impl ConnMacApp {
    /// Whether a panel group is open in a window. An update cannot hand such a window over yet, so
    /// it restarts Conn.
    pub(super) fn has_panel_windows(&self, cx: &App) -> bool {
        !self.panel_windows.groups.read(cx).get().groups().is_empty()
    }

    /// Reads the saved groups, once this process owns the app's state. A file that is broken or of
    /// another version is set aside, and there are no groups then.
    fn load_panel_windows(&mut self, cx: &mut Context<'_, Self>) {
        if self.panel_windows.loaded || !crate::handover::saves_allowed() {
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
    /// keyboard. Nothing happens in a copy that does not own the app yet.
    pub(super) fn restore_panel_windows(&mut self, cx: &mut Context<'_, Self>) {
        if !crate::handover::exclusive() {
            return;
        }
        self.load_panel_windows(cx);
        let groups = self.panel_windows.groups.read(cx).get().groups();
        let ids: Vec<WindowGroupId> = groups.iter().rev().map(|g| g.id().clone()).collect();
        if ids.is_empty() {
            return;
        }
        let app = cx.weak_entity();
        // The main window is still being made, and this app is borrowed.
        cx.defer(move |cx| {
            for id in &ids {
                open_group_window(&app, id, false, cx);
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
        if !crate::handover::exclusive() || !offered_in_window(&kind, &self.panel_addons) {
            return;
        }
        self.load_panel_windows(cx);
        let app = cx.weak_entity();
        if let WindowTarget::Group(id) = target
            && let Some(open) = self.panel_windows.open.get(id)
        {
            let (handle, view) = (open.handle, open.view.clone());
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, window, cx| {
                    let _ = view.update(cx, |view, cx| view.open(kind, None, false, cx));
                    window.activate_window();
                });
            });
            return;
        }
        let opened = self.panel_windows.groups.update(cx, |store, cx| {
            store.change(cx, |groups| {
                groups
                    .open_group(kind, None)
                    .map(|group| group.id().clone())
            })
        });
        if let Ok(id) = opened {
            cx.defer(move |cx| open_group_window(&app, &id, true, cx));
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
        let has_groups = !groups.groups().is_empty();
        if std::mem::replace(&mut self.panel_windows.had_groups, has_groups) != has_groups {
            // A warm copy of an update goes, or may start again.
            let app = cx.weak_entity();
            let main = self.preview_window;
            cx.defer(move |cx| {
                if let Some(main) = main {
                    let _ = main.update(cx, |_, window, cx| {
                        app.update(cx, |app, cx| app.reconcile_prewarm(window, cx))
                    });
                }
            });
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
            || !crate::handover::saves_allowed()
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
        if self.session_saves.quitting || !crate::handover::saves_allowed() {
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
            .filter(|_| self.panel_windows.loaded && crate::handover::saves_allowed())
        else {
            return true;
        };
        for open in self.panel_windows.open.values() {
            let view = open.view.clone();
            let _ = open.handle.update(cx, |_, window, cx| {
                view.update(cx, |view, cx| view.note_places(window, cx));
            });
        }
        let json = self.panel_windows.groups.read(cx).get().to_json();
        if self.panel_windows.written.is_none()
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
        let open = self.panel_windows.open.get(id)?;
        Some((open.handle, open.view.clone()))
    }

    #[cfg(test)]
    pub(crate) fn open_panel_windows_for_test(&self) -> usize {
        self.panel_windows.open.len()
    }
}

/// Opens the window of group `id`: where it was, or over the last used one, else over the main
/// window. A window that does not open leaves its group, and the others, as they are.
fn open_group_window(app: &WeakEntity<ConnMacApp>, id: &WindowGroupId, focus: bool, cx: &mut App) {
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
        ))
    });
    let Ok(Some((groups, links, Some(main), saved, below, last_size))) = read else {
        return;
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
            ..WindowOptions::default()
        },
        cx,
        |window, cx| cx.new(|cx| PanelWindow::new(id.clone(), groups, links, window, cx)),
    );
    let (handle, view) = match opened {
        Ok(opened) => opened,
        Err(error) => {
            log::warn!("could not open a panel window: {error}");
            return;
        }
    };
    if focus {
        let _ = handle.update(cx, |_, window, _| window.activate_window());
    }
    let _ = main.update(cx, |_, window, cx| {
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
    });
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
