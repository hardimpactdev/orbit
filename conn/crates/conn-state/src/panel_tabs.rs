//! The right panel's open tabs, as Conn's `rightPanelStore.ts`: an ordered list of surfaces and
//! the one that shows. Browser tabs are peers in that list (`browser:<tabId>`), so any number
//! of them can be open; every other kind opens once.

use std::collections::HashMap;

use serde::{Deserialize, Deserializer, Serialize};

use crate::OrbitDocumentRef;
use crate::layout::{
    BrowserTabId, MISSION_CONTROL_ADDON_ID, PanelSurface, RETIRED_TASKS_ADDON_ID,
    RIGHT_PANEL_DEFAULT_WIDTH, RightPanelTab,
};
use crate::thread_tabs::{
    Destination, EnvironmentId, Tab, TabId, TabKind, ThreadId, ThreadTabs, Title,
    merge_thread_tabs, random_tab_id, translate_retired_tabs,
};

/// The right panel's open tabs and the active one.
///
/// Every tab has a [`TabId`] that stays its own through moves, restarts and other devices, and a
/// title and destination that are safe to share. An add-on, a file and any other tab that opens
/// once has the same id on every device; each browser tab gets a random one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RightPanelTabs {
    tabs: Vec<PanelSurface>,
    /// What each of `tabs` shares, at the same index.
    views: Vec<TabView>,
    active: Option<TabId>,
    /// Browser tabs by when they last showed, oldest first. The newest still open is the one
    /// the Browser toggle and automation come back to (`activeTabId`, `latestSnapshot`).
    browser_recency: Vec<BrowserTabId>,
    next_browser: BrowserTabId,
    /// The last tab was closed, which other devices still have to hear. A panel that never had a
    /// tab has nothing to say.
    emptied: bool,
    /// Tabs another device opened that nobody has used here yet ([`Self::arrived`]).
    arrived: Vec<TabId>,
    /// Tabs another device closed that stay here for their unsaved work ([`Self::adopt`]). They
    /// are closed everywhere else, so they are neither shared nor saved.
    kept: Vec<TabId>,
    /// The last time the user or an agent here asked for the terminal, unless another device chose
    /// it since ([`Self::terminal_asked`]).
    terminal_asked: Option<u64>,
}

/// The part of a tab other devices may see.
#[derive(Clone, Debug, PartialEq, Eq)]
struct TabView {
    id: TabId,
    title: Option<Title>,
    destination: Option<Destination>,
}

impl TabView {
    fn new(surface: &PanelSurface) -> Self {
        let random = random_tab_id;
        let named = |name: &str| TabId::new(name).unwrap_or_else(random);
        let (id, destination) = match surface {
            PanelSurface::Browser(_) | PanelSurface::Kind(RightPanelTab::File) => (random(), None),
            PanelSurface::Kind(tab) => (named(&tab.as_serialized_str()), None),
            // The path itself may not be safe to share.
            PanelSurface::File(path) => (
                named(&format!("file:{:016x}", stable_hash(path))),
                Destination::file(path, None),
            ),
            PanelSurface::OrbitDocument(document) => (
                named(&format!(
                    "document:{:016x}",
                    stable_hash(&document.short_title())
                )),
                Destination::document(document.project(), document.entry()),
            ),
        };
        Self {
            id,
            title: None,
            destination,
        }
    }
}

/// A number no other request for a terminal has while the app runs.
fn next_terminal_request() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// FNV-1a: a tab's identity must not change with the build that computes it.
fn stable_hash(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// What [`RightPanelTabs::close`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClosedTab {
    /// The tab that shows now, if the closed one was active and another is left.
    pub activated: Option<PanelSurface>,
    /// No tab is left, so the panel closes (`isOpen: surfaces.length > 0`).
    pub was_last: bool,
}

/// What [`RightPanelTabs::adopt`] changed that the caller must act on.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AdoptedTabs {
    /// Tabs that now point somewhere else ([`RightPanelTabs::destination`]), new ones included.
    pub navigated: Vec<TabId>,
    /// Tabs whose title another device changed, new ones included.
    pub retitled: Vec<TabId>,
    /// Tabs another device closed. The caller closes their browsers.
    pub closed: Vec<PanelSurface>,
}

impl RightPanelTabs {
    /// The open tabs, in strip order.
    #[must_use]
    pub fn tabs(&self) -> &[PanelSurface] {
        &self.tabs
    }

    /// The tab that shows, if any is open.
    #[must_use]
    pub fn active(&self) -> Option<&PanelSurface> {
        self.surface(self.active.as_ref()?)
    }

    /// The open tabs with their identities, in strip order. Two can have equal surfaces: files that
    /// open only on the device that opened them.
    pub fn identified(&self) -> impl Iterator<Item = (&TabId, &PanelSurface)> {
        self.ids().zip(&self.tabs)
    }

    /// Whether the last tab was closed, here or on another device, as opposed to none ever opened.
    #[must_use]
    pub fn emptied(&self) -> bool {
        self.emptied
    }

    /// The open tabs' identities, in strip order.
    pub fn ids(&self) -> impl Iterator<Item = &TabId> {
        self.views.iter().map(|view| &view.id)
    }

    /// The identity of the tab that shows.
    #[must_use]
    pub fn active_id(&self) -> Option<&TabId> {
        self.active.as_ref()
    }

    /// The surface of tab `id`.
    #[must_use]
    pub fn surface(&self, id: &TabId) -> Option<&PanelSurface> {
        self.tabs.get(self.index_of_id(id)?)
    }

    /// Where tab `id` points, when that is safe to share.
    #[must_use]
    pub fn destination(&self, id: &TabId) -> Option<&Destination> {
        self.views.get(self.index_of_id(id)?)?.destination.as_ref()
    }

    /// The title a user, an agent or another device gave tab `id`.
    #[must_use]
    pub fn title(&self, id: &TabId) -> Option<&str> {
        let view = self.views.get(self.index_of_id(id)?)?;
        view.title.as_ref().map(Title::as_str)
    }

    /// The identity of the tab that shows `surface`: the active one if several do.
    #[must_use]
    pub fn id_of(&self, surface: &PanelSurface) -> Option<&TabId> {
        self.views.get(self.index_of(surface)?).map(|view| &view.id)
    }

    /// Whether another device opened tab `id` and nobody has used it here yet. Until then it
    /// starts nothing: no shell, and no page an agent could mistake for the one it opened.
    #[must_use]
    pub fn arrived(&self, id: &TabId) -> bool {
        self.arrived.contains(id)
    }

    /// The user or an agent used tab `id` here ([`Self::arrived`]).
    pub fn mark_used(&mut self, id: &TabId) {
        self.arrived.retain(|arrived| arrived != id);
    }

    /// Whether tab `id` is closed everywhere else and stays here only for its unsaved work.
    #[must_use]
    pub fn kept(&self, id: &TabId) -> bool {
        self.kept.contains(id)
    }

    /// Tab `id` closed everywhere, except here where closing it would lose work. The next
    /// [`Self::share`] says so.
    pub fn keep(&mut self, id: &TabId) {
        if self.index_of_id(id).is_some() && !self.kept(id) {
            self.kept.push(id.clone());
            self.mark_used(id);
            self.emptied = self.tabs.len() == self.kept.len();
        }
    }

    /// Which request here the terminal shows for. Each has a number of its own and may start one
    /// shell. A terminal that came from another device, from a restart or from another device's
    /// selection has none: it is only joined.
    #[must_use]
    pub fn terminal_asked(&self) -> Option<u64> {
        self.terminal_asked
    }

    /// These tabs come back after a restart, which asks for nothing.
    pub fn forget_terminal_request(&mut self) {
        self.terminal_asked = None;
    }

    /// The user asked for this thread's shell here, whoever opened its tab.
    pub fn ask_for_terminal(&mut self) {
        let terminal = PanelSurface::Kind(RightPanelTab::Terminal);
        if let Some(id) = self.id_of(&terminal).cloned() {
            self.mark_used(&id);
        }
        self.terminal_asked = Some(next_terminal_request());
    }

    fn index_of_id(&self, id: &TabId) -> Option<usize> {
        self.views.iter().position(|view| view.id == *id)
    }

    /// The tab that shows `surface`: the active one if several do.
    fn index_of(&self, surface: &PanelSurface) -> Option<usize> {
        self.active
            .as_ref()
            .and_then(|id| self.index_of_id(id))
            .filter(|index| self.tabs.get(*index) == Some(surface))
            .or_else(|| self.tabs.iter().position(|tab| tab == surface))
    }

    /// The browser tab the panel shows now or showed most recently, of those still open; a
    /// tab never shown (a background link) comes after those, in strip order.
    #[must_use]
    pub fn last_browser(&self) -> Option<BrowserTabId> {
        self.browser_recency
            .iter()
            .rev()
            .copied()
            .find(|id| self.tabs.contains(&PanelSurface::Browser(*id)))
            .or_else(|| self.browser_ids().next())
    }

    /// The ids of the open browser tabs, in strip order.
    pub fn browser_ids(&self) -> impl Iterator<Item = BrowserTabId> + '_ {
        self.tabs.iter().filter_map(|tab| match tab {
            PanelSurface::Browser(id) => Some(*id),
            _ => None,
        })
    }

    /// Shows `surface`, appending it when it is not open yet (`upsertSurface`).
    pub fn activate(&mut self, surface: PanelSurface) {
        let index = self
            .index_of(&surface)
            .unwrap_or_else(|| self.append(surface));
        self.show(index);
        self.use_shown();
    }

    /// The tab that shows was chosen here. A terminal another device opened takes more than a look:
    /// [`Self::open`] and [`Self::ask_for_terminal`] start a shell.
    fn use_shown(&mut self) {
        let Some(id) = self.active.clone() else {
            return;
        };
        if self.surface(&id) == Some(&PanelSurface::Kind(RightPanelTab::Terminal)) {
            self.terminal_asked = (!self.arrived(&id)).then(next_terminal_request);
        } else {
            self.mark_used(&id);
        }
    }

    /// Shows tab `id`. `false` when it is not open.
    pub fn select(&mut self, id: &TabId) -> bool {
        let index = self.index_of_id(id);
        if let Some(index) = index {
            self.show(index);
            self.use_shown();
        }
        index.is_some()
    }

    /// Opens a tab for `surface`, or shows it in the tab that has its identity already: a file that
    /// another device opened, whose path stayed there, until the same file is opened here.
    fn append(&mut self, surface: PanelSurface) -> usize {
        let view = TabView::new(&surface);
        if let Some(index) = self.index_of_id(&view.id) {
            self.tabs[index] = surface;
            return index;
        }
        self.views.push(view);
        self.tabs.push(surface);
        self.emptied = false;
        self.tabs.len() - 1
    }

    fn show(&mut self, index: usize) {
        if let Some(PanelSurface::Browser(id)) = self.tabs.get(index) {
            let id = *id;
            self.browser_recency.retain(|shown| *shown != id);
            self.browser_recency.push(id);
        }
        self.active = self.views.get(index).map(|view| view.id.clone());
    }

    /// Moves tab `id` to `index` in the strip, or to its end when `index` is past it. The same tab
    /// stays selected. `false` when `id` is not open.
    pub fn move_tab(&mut self, id: &TabId, index: usize) -> bool {
        let Some(from) = self.index_of_id(id) else {
            return false;
        };
        let to = index.min(self.tabs.len() - 1);
        let (tab, view) = (self.tabs.remove(from), self.views.remove(from));
        self.tabs.insert(to, tab);
        self.views.insert(to, view);
        true
    }

    /// Gives tab `id` a title of its own; an empty one, or one that is not safe to share, leaves
    /// it without. `false` when `id` is not open.
    pub fn rename(&mut self, id: &TabId, title: &str) -> bool {
        let Some(index) = self.index_of_id(id) else {
            return false;
        };
        self.views[index].title = Title::from_text(title);
        true
    }

    /// Records that tab `id` went to `destination`; `None` for one that is not safe to share, so
    /// other devices keep the tab without it. `false`, changing nothing, when `id` is not open or
    /// its kind cannot show that. A file's tab stays on its file and only changes line.
    pub fn navigate(&mut self, id: &TabId, destination: Option<Destination>) -> bool {
        let Some(index) = self.index_of_id(id) else {
            return false;
        };
        let surface = &self.tabs[index];
        let fits = if surface.kind() == RightPanelTab::File {
            destination.as_ref().and_then(file_surface).as_ref() == Some(surface)
        } else {
            destination.as_ref().is_none_or(|destination| {
                tab_kind(surface).is_some_and(|kind| destination.suits(&kind))
            })
        };
        if fits {
            self.views[index].destination = destination;
        }
        fits
    }

    /// Appends a new, empty browser tab and shows it (`addBrowserSurface`).
    pub fn new_browser(&mut self) -> BrowserTabId {
        let id = self.allocate_browser();
        self.activate(PanelSurface::Browser(id));
        id
    }

    /// Appends a new browser tab behind the active one, as a page's background-tab link does
    /// (`openUrlInPreview` with `background`).
    pub fn new_background_browser(&mut self) -> BrowserTabId {
        let id = self.allocate_browser();
        let index = self.append(PanelSurface::Browser(id));
        if self.active.is_none() {
            self.show(index);
        }
        id
    }

    /// The add menu's choice: Browser always adds a new tab (`createBrowserSurface`); other
    /// kinds show their one tab.
    pub fn add(&mut self, tab: RightPanelTab) -> PanelSurface {
        if tab == RightPanelTab::Browser {
            PanelSurface::Browser(self.new_browser())
        } else {
            self.open(tab)
        }
    }

    /// Shows the surface of kind `tab`. For Browser that is the tab shown last, else the first
    /// open one, else a new tab (`togglePreviewPanel`, `open(ref, "preview")`).
    pub fn open(&mut self, tab: RightPanelTab) -> PanelSurface {
        let surface = if tab == RightPanelTab::Browser {
            match self.last_browser() {
                Some(id) => PanelSurface::Browser(id),
                None => PanelSurface::Browser(self.allocate_browser()),
            }
        } else {
            PanelSurface::Kind(tab)
        };
        self.activate(surface.clone());
        if surface == PanelSurface::Kind(RightPanelTab::Terminal) {
            self.ask_for_terminal();
        }
        surface
    }

    /// Closes `surface` (`closeSurface`): the tab now at its place shows, else the last one.
    /// `None` when it was not open.
    pub fn close(&mut self, surface: &PanelSurface) -> Option<ClosedTab> {
        self.close_at(self.index_of(surface)?)
    }

    /// Closes tab `id`, as [`Self::close`] does.
    pub fn close_id(&mut self, id: &TabId) -> Option<ClosedTab> {
        self.close_at(self.index_of_id(id)?)
    }

    fn close_at(&mut self, index: usize) -> Option<ClosedTab> {
        let surface = self.tabs.remove(index);
        let view = self.views.remove(index);
        match surface {
            PanelSurface::Browser(id) => self.browser_recency.retain(|shown| *shown != id),
            PanelSurface::Kind(RightPanelTab::Terminal) => self.terminal_asked = None,
            _ => {}
        }
        self.mark_used(&view.id);
        // Other devices know a kept tab is closed already.
        match self.kept.iter().position(|id| *id == view.id) {
            Some(kept) => {
                self.kept.remove(kept);
            }
            None => self.emptied = self.tabs.len() == self.kept.len(),
        }
        let mut activated = None;
        if self.active.as_ref() == Some(&view.id) {
            self.active = None;
            if let Some(last) = self.tabs.len().checked_sub(1) {
                self.show(index.min(last));
                activated = self.active().cloned();
            }
        }
        Some(ClosedTab {
            activated,
            was_last: self.tabs.is_empty(),
        })
    }

    fn allocate_browser(&mut self) -> BrowserTabId {
        self.next_browser += 1;
        self.next_browser
    }

    /// These tabs as thread `owner` shares them: identities, order, selection, and the titles and
    /// destinations that are safe. Local ids, addresses and paths that are not safe, and every
    /// other part of the panel stay here. `None` for a panel that never had a tab, or an owner no
    /// other device could name.
    #[must_use]
    pub fn share(&self, owner: &PanelOwner) -> Option<ThreadTabs> {
        if self.tabs.len() == self.kept.len() && !self.emptied {
            return None;
        }
        Some(self.shared_as(
            EnvironmentId::new(&owner.environment)?,
            ThreadId::new(&owner.thread)?,
        ))
    }

    fn shared_as(&self, environment_id: EnvironmentId, thread_id: ThreadId) -> ThreadTabs {
        let tabs: Vec<Tab> = self
            .tabs
            .iter()
            .zip(&self.views)
            .filter(|(_, view)| !self.kept.contains(&view.id))
            .filter_map(|(surface, view)| {
                Some(Tab {
                    id: view.id.clone(),
                    kind: tab_kind(surface)?,
                    title: view.title.clone(),
                    destination: view.destination.clone(),
                })
            })
            .collect();
        let selected = self.active.clone();
        ThreadTabs {
            environment_id,
            thread_id,
            selected: selected.filter(|id| tabs.iter().any(|tab| tab.id == *id)),
            tabs,
            closed: Vec::new(),
        }
    }

    /// Takes over `result`, the merge of `sent` with what other devices shared. `sent` is what
    /// [`Self::share`] answered for that merge. Changes made here since then are kept.
    ///
    /// A tab that only lost its destination stays where it is: another device went somewhere it
    /// cannot share. A tab another device closed stays here, out of what is shared, while
    /// `unsaved` says closing it would lose work.
    pub fn adopt(
        &mut self,
        sent: Option<&ThreadTabs>,
        result: &ThreadTabs,
        unsaved: impl Fn(&PanelSurface) -> bool,
    ) -> AdoptedTabs {
        let now = self.shared_as(result.environment_id.clone(), result.thread_id.clone());
        let merged = merge_thread_tabs(sent, &now, Some(result));
        let mut adopted = AdoptedTabs::default();
        let mut old: Vec<(PanelSurface, TabView)> = std::mem::take(&mut self.tabs)
            .into_iter()
            .zip(std::mem::take(&mut self.views))
            .collect();
        for tab in merged.tabs {
            let known = old.iter().position(|(_, view)| view.id == tab.id);
            let known = known.map(|index| old.remove(index));
            if known.is_none() {
                self.arrived.push(tab.id.clone());
            }
            self.kept.retain(|id| *id != tab.id);
            let moved = known.as_ref().map(|(_, view)| &view.destination) != Some(&tab.destination);
            if moved && tab.destination.is_some() {
                adopted.navigated.push(tab.id.clone());
            }
            if known.as_ref().map(|(_, view)| &view.title) != Some(&tab.title) {
                adopted.retitled.push(tab.id.clone());
            }
            let file = tab.destination.as_ref().and_then(file_surface);
            let surface = file.or(known.map(|(surface, _)| surface));
            let surface = surface.unwrap_or_else(|| match &tab.kind {
                TabKind::Browser => PanelSurface::Browser(self.allocate_browser()),
                kind => PanelSurface::Kind(panel_tab(kind)),
            });
            self.tabs.push(surface);
            self.views.push(TabView {
                id: tab.id,
                title: tab.title,
                destination: tab.destination,
            });
        }
        for (surface, view) in old {
            // One that was never shared can have been closed by no one else.
            let local = tab_kind(&surface).is_none() || self.kept.contains(&view.id);
            if local || unsaved(&surface) {
                if !local {
                    self.kept.push(view.id.clone());
                }
                self.tabs.push(surface);
                self.views.push(view);
            } else {
                self.arrived.retain(|id| *id != view.id);
                if let PanelSurface::Browser(id) = surface {
                    self.browser_recency.retain(|shown| *shown != id);
                }
                adopted.closed.push(surface);
            }
        }
        self.emptied = self.tabs.len() == self.kept.len();
        // A kept tab that shows stays: its work is why it is still here.
        let shows_kept = self
            .active
            .as_ref()
            .is_some_and(|id| self.kept.contains(id));
        if merged.selected != self.active && !shows_kept {
            self.show_followed(merged.selected.as_ref());
        }
        adopted
    }

    /// Shows tab `selected`, the one that shows on the other devices, else the one that shows here
    /// already. Nobody here chose it: a terminal that shows this way joins its shell and starts none,
    /// whatever was asked for before.
    fn show_followed(&mut self, selected: Option<&TabId>) {
        let selected = selected.or(self.active.as_ref());
        match selected.and_then(|id| self.index_of_id(id)) {
            Some(index) => self.show(index),
            None => self.active = None,
        }
        if self.active() == Some(&PanelSurface::Kind(RightPanelTab::Terminal)) {
            self.terminal_asked = None;
        }
    }
}

/// The shared kind of `surface`; `None` for an add-on whose id no configuration allows.
fn tab_kind(surface: &PanelSurface) -> Option<TabKind> {
    TabKind::parse(&surface.kind().as_serialized_str())
}

fn panel_tab(kind: &TabKind) -> RightPanelTab {
    match kind {
        TabKind::Files => RightPanelTab::Files,
        TabKind::Diff => RightPanelTab::Diff,
        TabKind::Terminal => RightPanelTab::Terminal,
        TabKind::Browser => RightPanelTab::Browser,
        TabKind::Database => RightPanelTab::Database,
        TabKind::PullRequests => RightPanelTab::Addon(MISSION_CONTROL_ADDON_ID.to_owned()),
        TabKind::Device => RightPanelTab::Device,
        TabKind::File => RightPanelTab::File,
        TabKind::Addon(id) => RightPanelTab::Addon(id.clone()),
    }
}

/// The file or document tab `destination` names.
fn file_surface(destination: &Destination) -> Option<PanelSurface> {
    match destination {
        Destination::File { path, .. } => Some(PanelSurface::File(path.as_str().to_owned())),
        Destination::Document { project, entry } => {
            OrbitDocumentRef::new(project.as_str(), entry.get()).map(PanelSurface::OrbitDocument)
        }
        _ => None,
    }
}

/// One thread's right panel: its tabs, whether it shows (`ThreadRightPanelState` and
/// `ThreadPanelVisibility.inlineOpen`), whether it fills the window, whether the terminal drawer
/// is open under the chat, and the width it was left at.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ThreadPanel {
    pub tabs: RightPanelTabs,
    pub open: bool,
    pub maximized: bool,
    pub terminal_open: bool,
    /// `None` until the thread is left once: it then takes the width the window had.
    pub width: Option<f32>,
}

impl ThreadPanel {
    /// Something here differs from a thread that never touched its panel. A width the user
    /// dragged to counts, so closing the last tab does not lose it.
    fn worth_keeping(&self) -> bool {
        self.open
            || self.maximized
            || self.terminal_open
            || !self.tabs.tabs().is_empty()
            || self.tabs.emptied
            || self
                .width
                .is_some_and(|width| width != RIGHT_PANEL_DEFAULT_WIDTH)
    }
}

/// Whose right panel: a thread or draft id on the environment it lives on. Two environments
/// can hold the same thread id; their panels are separate, and a panel request reaches only the
/// panel whose owner matches both.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PanelOwner {
    pub environment: String,
    pub thread: String,
}

impl PanelOwner {
    #[must_use]
    pub fn new(environment: impl Into<String>, thread: impl Into<String>) -> Self {
        Self {
            environment: environment.into(),
            thread: thread.into(),
        }
    }
}

/// Every thread's right panel, as `rightPanelStore.byThreadKey`. The shown thread's panel lives
/// with the caller; the others wait here. Browser tab ids are unique across threads, so one
/// browser per id can stay alive, page state and all, while its thread is not shown.
///
/// Nothing leaves because a thread went missing from a list: only [`Self::forget`] releases a
/// panel. What is written to disk is bounded by [`MAX_SAVED_THREAD_PANELS`].
#[derive(Clone, Debug, Default)]
pub struct ThreadPanels {
    owner: Option<PanelOwner>,
    parked: HashMap<PanelOwner, ThreadPanel>,
    /// Owners by when they last showed or were prepared, oldest first.
    recency: Vec<PanelOwner>,
    next_browser: BrowserTabId,
}

impl ThreadPanels {
    /// The thread whose panel the caller holds.
    #[must_use]
    pub fn owner(&self) -> Option<&PanelOwner> {
        self.owner.as_ref()
    }

    /// Makes `owner` the shown thread: parks `current` for the old owner and puts the new
    /// owner's panel in its place. `false` when `owner` already shows.
    pub fn switch(&mut self, owner: Option<PanelOwner>, current: &mut ThreadPanel) -> bool {
        if self.owner == owner {
            return false;
        }
        let next = owner
            .as_ref()
            .and_then(|key| self.parked.remove(key))
            .unwrap_or_default();
        let old = std::mem::replace(current, next);
        self.next_browser = self.next_browser.max(old.tabs.next_browser);
        if let Some(key) = self.owner.take()
            && old.worth_keeping()
        {
            self.parked.insert(key, old);
        }
        current.tabs.next_browser = self.next_browser;
        if let Some(key) = &owner {
            self.touch(key);
        }
        self.owner = owner;
        true
    }

    /// Opens a tab of kind `tab` on a thread that is not shown, so it is there when the thread
    /// shows (`preparePanel`). `shown` is the shown thread's tabs, which share the id range.
    pub fn prepare(&mut self, owner: &PanelOwner, tab: RightPanelTab, shown: &mut RightPanelTabs) {
        self.update_parked(owner, shown, |tabs| {
            tabs.open(tab);
        });
        self.mark_open(owner);
    }

    /// Shows browser tab `id`, one of thread `owner`'s, when that thread shows next.
    pub fn prepare_browser(
        &mut self,
        owner: &PanelOwner,
        id: BrowserTabId,
        shown: &mut RightPanelTabs,
    ) {
        self.update_parked(owner, shown, |tabs| {
            tabs.activate(PanelSurface::Browser(id));
        });
        self.mark_open(owner);
    }

    /// Lets go of `surface`, a tab of thread `owner` that another device closed and that stayed for
    /// its unsaved work. Tab `next` shows in its place, as it does on the other devices. Whether it
    /// was such a tab.
    pub fn release(
        &mut self,
        owner: &PanelOwner,
        surface: &PanelSurface,
        next: Option<&TabId>,
        shown: &mut RightPanelTabs,
    ) -> bool {
        let Some(tabs) = self.tabs_mut(owner, shown) else {
            return false;
        };
        let Some(at) = tabs
            .index_of(surface)
            .filter(|at| tabs.kept(&tabs.views[*at].id))
        else {
            return false;
        };
        let showed = tabs.active.as_ref() == Some(&tabs.views[at].id);
        tabs.close_at(at);
        if showed {
            tabs.show_followed(next.filter(|id| tabs.index_of_id(id).is_some()));
        }
        if tabs.tabs.is_empty()
            && let Some(panel) = self.parked.get_mut(owner)
        {
            panel.open = false;
        }
        true
    }

    /// Close a tab on a parked thread without selecting it.
    pub fn close_parked_tab(&mut self, owner: &PanelOwner, surface: &PanelSurface) {
        if let Some(panel) = self.parked.get_mut(owner)
            && let Some(closed) = panel.tabs.close(surface)
            && closed.was_last
        {
            panel.open = false;
        }
    }

    /// Adds a browser tab to a thread that is not shown, as a link on one of its pages asks
    /// (`openUrlInPreview`): shown next unless `background`.
    pub fn open_parked_browser(
        &mut self,
        owner: &PanelOwner,
        background: bool,
        shown: &mut RightPanelTabs,
    ) -> BrowserTabId {
        self.update_parked(owner, shown, |tabs| {
            if background {
                tabs.new_background_browser()
            } else {
                tabs.new_browser()
            }
        })
    }

    /// Changes the tabs of thread `owner`, which is not shown. Browser ids stay unique across
    /// threads: `shown` shares their range.
    fn update_parked<R>(
        &mut self,
        owner: &PanelOwner,
        shown: &mut RightPanelTabs,
        change: impl FnOnce(&mut RightPanelTabs) -> R,
    ) -> R {
        debug_assert_ne!(
            self.owner.as_ref(),
            Some(owner),
            "the caller opens tabs on the shown thread itself"
        );
        let panel = self.parked.entry(owner.clone()).or_default();
        panel.tabs.next_browser = self.next_browser.max(shown.next_browser);
        let out = change(&mut panel.tabs);
        self.next_browser = panel.tabs.next_browser;
        shown.next_browser = self.next_browser;
        self.touch(owner);
        out
    }

    fn mark_open(&mut self, owner: &PanelOwner) {
        if let Some(panel) = self.parked.get_mut(owner) {
            panel.open = true;
        }
    }

    /// A draft became thread `thread` on the same environment: its panel goes with it.
    pub fn rename(&mut self, old: &PanelOwner, thread: String) {
        let new = PanelOwner::new(old.environment.clone(), thread);
        if let Some(entry) = self.recency.iter_mut().find(|key| *key == old) {
            entry.clone_from(&new);
        }
        if self.owner.as_ref() == Some(old) {
            self.owner = Some(new);
        } else if let Some(panel) = self.parked.remove(old) {
            self.parked.insert(new, panel);
        }
    }

    /// Drops a deleted thread's or expired draft's parked panel and returns its browser tabs,
    /// whose browsers the caller closes.
    pub fn forget(&mut self, owner: &PanelOwner) -> Vec<BrowserTabId> {
        self.recency.retain(|key| key != owner);
        self.parked
            .remove(owner)
            .map(|panel| panel.tabs.browser_ids().collect())
            .unwrap_or_default()
    }

    /// Every thread's tabs: the shown thread's (`shown`) first, then each parked thread's.
    fn every_panel<'a>(
        &'a self,
        shown: &'a RightPanelTabs,
    ) -> impl Iterator<Item = (&'a PanelOwner, &'a RightPanelTabs)> + 'a {
        let current = self.owner.as_ref().map(|owner| (owner, shown));
        let parked = self
            .parked
            .iter()
            .filter(|(owner, _)| self.owner.as_ref() != Some(*owner))
            .map(|(owner, panel)| (owner, &panel.tabs));
        current.into_iter().chain(parked)
    }

    /// The tabs of thread `owner`, shown or not, to record what its pages show. It does not count
    /// as showing the thread or as a change made in it.
    pub fn tabs_mut<'a>(
        &'a mut self,
        owner: &PanelOwner,
        shown: &'a mut RightPanelTabs,
    ) -> Option<&'a mut RightPanelTabs> {
        if self.owner.as_ref() == Some(owner) {
            return Some(shown);
        }
        self.parked.get_mut(owner).map(|panel| &mut panel.tabs)
    }

    /// Every open tab with its thread: the shown thread's first.
    #[must_use]
    pub fn all_tabs(&self, shown: &RightPanelTabs) -> Vec<(PanelOwner, PanelSurface, TabId)> {
        self.every_panel(shown)
            .flat_map(|(owner, tabs)| {
                let tabs = tabs.tabs.iter().zip(&tabs.views);
                tabs.map(|(surface, view)| (owner.clone(), surface.clone(), view.id.clone()))
            })
            .collect()
    }

    /// Where tab `id` of thread `owner` points ([`RightPanelTabs::destination`]).
    #[must_use]
    pub fn destination<'a>(
        &'a self,
        owner: &PanelOwner,
        id: &TabId,
        shown: &'a RightPanelTabs,
    ) -> Option<&'a Destination> {
        self.tabs(owner, shown)?.destination(id)
    }

    /// The tabs of thread `owner`, shown or not.
    #[must_use]
    pub fn tabs<'a>(
        &'a self,
        owner: &PanelOwner,
        shown: &'a RightPanelTabs,
    ) -> Option<&'a RightPanelTabs> {
        if self.owner.as_ref() == Some(owner) {
            return Some(shown);
        }
        self.parked.get(owner).map(|panel| &panel.tabs)
    }

    /// Closes every tab of a deleted thread and returns its browser tabs, whose browsers the
    /// caller closes. Unlike [`Self::forget`] it leaves the emptied panel, so other devices hear
    /// of it. `owner` is not shown.
    pub fn close_all(&mut self, owner: &PanelOwner) -> Vec<BrowserTabId> {
        let Some(panel) = self.parked.get_mut(owner) else {
            return Vec::new();
        };
        let browsers = panel.tabs.browser_ids().collect();
        let emptied = panel.tabs.emptied || !panel.tabs.tabs.is_empty();
        *panel = ThreadPanel::default();
        panel.tabs.emptied = emptied;
        browsers
    }

    /// Browser ids of these panels start after every id `other` gave out, so both can hold live
    /// pages in one window.
    pub fn number_browsers_after(&mut self, other: &Self) {
        self.next_browser = self.next_browser.max(other.next_browser);
    }

    /// Browser ids of these panels and of `shown`, the caller's tabs, start after every id either
    /// gave out.
    pub fn number_browsers_with(&mut self, shown: &mut RightPanelTabs) {
        self.next_browser = self.next_browser.max(shown.next_browser);
        shown.next_browser = self.next_browser;
    }

    /// Lists every open `(owner, browser_tab_id)` across the shown thread and all parked threads.
    #[must_use]
    pub fn all_browser_tabs(&self, shown: &RightPanelTabs) -> Vec<(PanelOwner, BrowserTabId)> {
        self.every_panel(shown)
            .flat_map(|(owner, tabs)| tabs.browser_ids().map(|id| (owner.clone(), id)))
            .collect()
    }

    /// Lists every open `(owner, add-on id)` web-panel tab across the shown thread and all
    /// parked threads.
    #[must_use]
    pub fn all_addon_tabs(&self, shown: &RightPanelTabs) -> Vec<(PanelOwner, String)> {
        self.every_panel(shown)
            .flat_map(|(owner, tabs)| {
                tabs.tabs().iter().filter_map(|tab| match tab {
                    PanelSurface::Kind(RightPanelTab::Addon(id)) => {
                        Some((owner.clone(), id.clone()))
                    }
                    _ => None,
                })
            })
            .collect()
    }

    /// Changes the tabs of thread `owner`, shown or not, as an agent working in any thread does.
    pub fn change_tabs<R>(
        &mut self,
        owner: &PanelOwner,
        shown: &mut RightPanelTabs,
        change: impl FnOnce(&mut RightPanelTabs) -> R,
    ) -> R {
        if self.owner.as_ref() == Some(owner) {
            return change(shown);
        }
        let out = self.update_parked(owner, shown, change);
        if let Some(panel) = self.parked.get_mut(owner) {
            panel.open &= !panel.tabs.tabs().is_empty();
        }
        out
    }

    /// Every thread's shared tabs ([`RightPanelTabs::share`]), the shown thread's included.
    #[must_use]
    pub fn share(&self, shown: &RightPanelTabs) -> Vec<ThreadTabs> {
        self.every_panel(shown)
            .filter_map(|(owner, tabs)| tabs.share(owner))
            .collect()
    }

    /// Takes over one thread's merged tabs ([`RightPanelTabs::adopt`]), shown or not. It never
    /// shows a thread, opens the shown panel or counts as showing one. The panel of a thread that
    /// had no tabs here opens with them when the user next shows that thread.
    pub fn adopt(
        &mut self,
        sent: Option<&ThreadTabs>,
        result: &ThreadTabs,
        shown: &mut RightPanelTabs,
        unsaved: impl Fn(&PanelSurface) -> bool,
    ) -> AdoptedTabs {
        let owner = PanelOwner::new(result.environment_id.as_str(), result.thread_id.as_str());
        self.next_browser = self.next_browser.max(shown.next_browser);
        shown.next_browser = self.next_browser;
        if self.owner.as_ref() == Some(&owner) {
            let adopted = shown.adopt(sent, result, unsaved);
            self.next_browser = shown.next_browser;
            return adopted;
        }
        if !self.parked.contains_key(&owner) && result.tabs.is_empty() {
            return AdoptedTabs::default();
        }
        if !self.recency.contains(&owner) {
            self.recency.insert(0, owner.clone());
        }
        let panel = self.parked.entry(owner).or_default();
        panel.tabs.next_browser = self.next_browser;
        let had_tabs = !panel.tabs.tabs().is_empty();
        let adopted = panel.tabs.adopt(sent, result, unsaved);
        panel.open = (panel.open || !had_tabs) && !panel.tabs.tabs().is_empty();
        self.next_browser = panel.tabs.next_browser;
        shown.next_browser = self.next_browser;
        adopted
    }

    /// Finds the [`PanelOwner`] that owns browser tab `tab_id`, searching the shown thread first
    /// and then parked threads.
    #[must_use]
    pub fn owner_of_browser(
        &self,
        tab_id: BrowserTabId,
        shown: &RightPanelTabs,
    ) -> Option<PanelOwner> {
        if let Some(owner) = &self.owner
            && shown.browser_ids().any(|id| id == tab_id)
        {
            return Some(owner.clone());
        }
        self.parked.iter().find_map(|(owner, panel)| {
            panel
                .tabs
                .browser_ids()
                .any(|id| id == tab_id)
                .then(|| owner.clone())
        })
    }

    /// What to write to disk: the most recent [`MAX_SAVED_THREAD_PANELS`] panels that hold
    /// anything, `shown` (the owner's) included. `url` gives a browser tab's address.
    #[must_use]
    pub fn save(
        &self,
        shown: &ThreadPanel,
        url: impl Fn(BrowserTabId) -> Option<String>,
    ) -> SavedThreadPanels {
        let threads = self
            .recency
            .iter()
            .rev()
            .filter_map(|key| {
                let panel = if self.owner.as_ref() == Some(key) {
                    shown
                } else {
                    self.parked.get(key)?
                };
                panel
                    .worth_keeping()
                    .then(|| SavedThreadPanel::new(key, panel, &url))
            })
            .take(MAX_SAVED_THREAD_PANELS)
            .collect();
        SavedThreadPanels {
            version: SavedThreadPanels::VERSION,
            primary_environment: None,
            threads,
        }
    }

    /// Reads back what [`Self::save`] wrote, for threads this session has not shown or prepared
    /// yet. Returns the restored browser tabs with the address each should load. `shown` is the
    /// shown thread's tabs, which share the id range.
    pub fn restore(
        &mut self,
        saved: SavedThreadPanels,
        shown: &mut RightPanelTabs,
    ) -> Vec<(BrowserTabId, String)> {
        self.next_browser = self.next_browser.max(shown.next_browser);
        let mut addresses = Vec::new();
        // Saved newest first; recency is oldest first.
        for thread in saved.threads.into_iter().rev() {
            if self.owner.as_ref() == Some(&thread.owner) || self.recency.contains(&thread.owner) {
                continue;
            }
            let mut tabs = RightPanelTabs::default();
            let mut active = None;
            // Each kind's shared tabs in order, as the saved surfaces of that kind are.
            let shared = thread.shared.map(|shared| shared.tabs);
            tabs.emptied = shared.as_ref().is_some_and(Vec::is_empty) && thread.tabs.is_empty();
            let mut shared = shared.unwrap_or_default();
            for (index, saved) in thread.tabs.into_iter().enumerate() {
                let kind = TabKind::parse(&saved.kind().as_serialized_str());
                let view = shared
                    .iter()
                    .position(|tab| Some(&tab.kind) == kind.as_ref());
                let view = view.map(|index| shared.remove(index));
                let surface = match saved {
                    // A document, or a file no other device could name: known by its shared tab.
                    SavedSurface::Panel {
                        tab: RightPanelTab::File,
                    } => {
                        let Some(view) = &view else { continue };
                        let file = view.destination.as_ref().and_then(file_surface);
                        file.unwrap_or(PanelSurface::Kind(RightPanelTab::File))
                    }
                    SavedSurface::Panel { tab } => PanelSurface::Kind(tab),
                    SavedSurface::File { path } => PanelSurface::File(path),
                    SavedSurface::Browser { url } => {
                        self.next_browser += 1;
                        // The page is gone, so the tab goes where it was last known to be: `url`
                        // may be a form that another device had moved it on from, or a redirect.
                        // It stands alone where the tab points nowhere safe to share.
                        let place = match view.as_ref().and_then(|view| view.destination.as_ref()) {
                            Some(Destination::Url { url }) => Some(url.as_str().to_owned()),
                            _ => url,
                        };
                        if let Some(url) = place {
                            addresses.push((self.next_browser, url));
                        }
                        PanelSurface::Browser(self.next_browser)
                    }
                };
                let at = tabs.append(surface);
                if let Some(view) = view {
                    tabs.views[at] = TabView {
                        id: view.id,
                        title: view.title,
                        destination: view.destination,
                    };
                }
                if thread.active == Some(index) {
                    active = Some(at);
                }
            }
            if let Some(active) = active {
                tabs.show(active);
            }
            tabs.arrived = thread.arrived;
            tabs.arrived
                .retain(|id| tabs.views.iter().any(|view| view.id == *id));
            let panel = ThreadPanel {
                tabs,
                open: thread.open,
                maximized: thread.maximized,
                terminal_open: thread.terminal_open,
                width: thread.width,
            };
            self.recency.push(thread.owner.clone());
            self.parked.insert(thread.owner, panel);
        }
        shown.next_browser = self.next_browser;
        addresses
    }

    /// Like [`Self::restore`], but `saved` is the whole truth: another process wrote it last (an
    /// update handover). Every panel here, the shown thread's too, is replaced or dropped; the
    /// shown owner is cleared, so the caller's next [`Self::switch`] puts its saved panel (or a
    /// fresh one) in place. Browser ids keep counting up.
    pub fn restore_replacing(
        &mut self,
        saved: SavedThreadPanels,
        shown: &mut RightPanelTabs,
    ) -> Vec<(BrowserTabId, String)> {
        self.parked.clear();
        self.recency.clear();
        self.owner = None;
        self.restore(saved, shown)
    }

    fn touch(&mut self, owner: &PanelOwner) {
        self.recency.retain(|key| key != owner);
        self.recency.push(owner.clone());
    }
}

/// How many threads' panels are written to disk, the most recently shown first.
pub const MAX_SAVED_THREAD_PANELS: usize = 200;

/// Every thread's right panel as written to disk (`persist` of `rightPanelStore`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedThreadPanels {
    /// [`Self::VERSION`]. Required: a file without it is from before this format.
    pub version: u32,
    /// The environment id the primary server reported last. At launch it keys the primary's
    /// panels until the server confirms it, or names another id and starts fresh.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary_environment: Option<String>,
    /// Newest first.
    pub threads: Vec<SavedThreadPanel>,
}

impl SavedThreadPanels {
    pub const VERSION: u32 = 1;

    #[must_use]
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    /// Takes over a file from before tabs were shared: a browser tab's shared form gets the address
    /// it was saved with, when that is safe to share. Later files say themselves where a tab points,
    /// and why one points nowhere.
    pub fn name_browser_pages(&mut self) {
        for thread in &mut self.threads {
            let is_browser = |saved: &SavedSurface| matches!(saved, SavedSurface::Browser { .. });
            if !thread.tabs.iter().any(is_browser) {
                continue;
            }
            let owner = &thread.owner;
            let ids = EnvironmentId::new(&owner.environment).zip(ThreadId::new(&owner.thread));
            let Some((environment_id, thread_id)) = ids else {
                continue;
            };
            let shared = thread.shared.get_or_insert_with(|| ThreadTabs {
                environment_id,
                thread_id,
                tabs: Vec::new(),
                selected: None,
                closed: Vec::new(),
            });
            let mut known = shared.tabs.iter_mut();
            let mut added = Vec::new();
            for saved in &thread.tabs {
                let SavedSurface::Browser { url } = saved else {
                    continue;
                };
                let page = url.as_deref().and_then(Destination::url);
                match known.find(|tab| tab.kind == TabKind::Browser) {
                    // That build moved only the saved address.
                    Some(tab) => tab.destination = page,
                    None => added.push(Tab {
                        id: random_tab_id(),
                        kind: TabKind::Browser,
                        title: None,
                        destination: page,
                    }),
                }
            }
            shared.tabs.extend(added);
        }
    }

    /// Reads a saved file of this format; `None` for anything else, which the caller sets aside.
    #[must_use]
    pub fn from_json(json: &str) -> Option<Self> {
        serde_json::from_str::<Self>(json)
            .ok()
            .filter(|saved| saved.version == Self::VERSION)
    }
}

/// One thread's saved right panel.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedThreadPanel {
    pub owner: PanelOwner,
    #[serde(default)]
    pub open: bool,
    #[serde(default)]
    pub maximized: bool,
    #[serde(default)]
    pub terminal_open: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<f32>,
    #[serde(default)]
    pub tabs: Vec<SavedSurface>,
    /// Index of the active tab in `tabs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<usize>,
    /// The tabs as other devices know them: `tabs` holds what only this machine may see, and this
    /// their identities, titles and destinations. A file from before it, or one an older build
    /// wrote, has none: its browser tabs then get new identities.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_shared"
    )]
    pub shared: Option<ThreadTabs>,
    /// The tabs another device opened that nobody has used here yet ([`RightPanelTabs::arrived`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub arrived: Vec<TabId>,
}

/// Unusable shared tabs drop only themselves, never the saved layout.
fn deserialize_shared<'de, D: Deserializer<'de>>(de: D) -> Result<Option<ThreadTabs>, D::Error> {
    let value = serde_json::Value::deserialize(de)?;
    Ok(serde_json::from_value(value).ok())
}

/// Rewrites tabs older builds saved. A tab of a retired surface becomes its add-on, and joins that
/// one's tab when both were open, going where [`translate_retired_tabs`] says. Browser tabs never join, and neither do the bare file
/// panels that stand for Orbit documents: each is a tab of its own, told apart by `shared`. A tab
/// of the retired Tasks surface (`"tasks"` and `"addon:tasks-addon"`, both decoding as the retired
/// Tasks add-on) is dropped: its board lives in the Mission Control add-on now, which the user
/// opens on its own. A thread whose shown tab was dropped shows the surviving tab before it (the
/// first surviving tab when none precedes it), and none only when no tab survives.
pub fn normalize_retired_panel_tabs(saved: &mut SavedThreadPanels) {
    let retired_tasks = RightPanelTab::Addon(RETIRED_TASKS_ADDON_ID.to_owned());
    for thread in &mut saved.threads {
        if let Some((joined, id)) = thread.shared.as_mut().and_then(translate_retired_tabs) {
            // A tab nobody used here stays so only when that held for all that joined.
            let unused = joined.iter().all(|tab| thread.arrived.contains(tab));
            thread.arrived.retain(|tab| !joined.contains(tab));
            if unused {
                thread.arrived.push(id);
            }
        }
        let old_active = thread.active;
        let mut new_active = None;
        // How many surviving tabs preceded the shown tab, when retirement dropped it.
        let mut dropped_active_after = None;
        let mut out = Vec::with_capacity(thread.tabs.len());
        for (old_idx, surface) in thread.tabs.drain(..).enumerate() {
            if matches!(&surface, SavedSurface::Panel { tab } if *tab == retired_tasks) {
                if old_active == Some(old_idx) {
                    dropped_active_after = Some(out.len());
                }
                continue;
            }
            let stands_alone = matches!(
                surface,
                SavedSurface::Browser { .. }
                    | SavedSurface::Panel {
                        tab: RightPanelTab::File
                    }
            );
            let target_idx = if stands_alone {
                let idx = out.len();
                out.push(surface);
                idx
            } else {
                match out.iter().position(|entry| entry == &surface) {
                    Some(existing_idx) => existing_idx,
                    None => {
                        let idx = out.len();
                        out.push(surface);
                        idx
                    }
                }
            };
            if old_active == Some(old_idx) {
                new_active = Some(target_idx);
            }
        }
        if let Some(before) = dropped_active_after {
            new_active = Some(before.saturating_sub(1));
        }
        thread.tabs = out;
        thread.active = new_active.filter(|&idx| idx < thread.tabs.len());
    }
}

impl SavedThreadPanel {
    fn new(
        owner: &PanelOwner,
        panel: &ThreadPanel,
        url: &impl Fn(BrowserTabId) -> Option<String>,
    ) -> Self {
        // A kept tab goes with its unsaved work, which no restart keeps.
        let tabs = || {
            let tabs = panel.tabs.tabs.iter().zip(&panel.tabs.views);
            tabs.filter(|(_, view)| !panel.tabs.kept.contains(&view.id))
        };
        Self {
            owner: owner.clone(),
            open: panel.open,
            maximized: panel.maximized,
            terminal_open: panel.terminal_open,
            width: panel.width,
            active: tabs().position(|(_, view)| panel.tabs.active.as_ref() == Some(&view.id)),
            shared: panel.tabs.share(owner),
            arrived: panel.tabs.arrived.clone(),
            tabs: tabs()
                .map(|(surface, _)| match surface {
                    PanelSurface::Kind(tab) => SavedSurface::Panel { tab: tab.clone() },
                    PanelSurface::File(path) => SavedSurface::File { path: path.clone() },
                    PanelSurface::Browser(id) => SavedSurface::Browser { url: url(*id) },
                    // An Orbit document is read fresh from Hub each time: it is saved as a bare
                    // file panel, which an older build drops, and its shared tab names it.
                    PanelSurface::OrbitDocument(_) => SavedSurface::Panel {
                        tab: RightPanelTab::File,
                    },
                })
                .collect(),
        }
    }
}

/// A saved tab. Browser tabs keep their address; their local ids are made again on restore.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum SavedSurface {
    Panel {
        tab: RightPanelTab,
    },
    File {
        path: String,
    },
    Browser {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
    },
}

impl SavedSurface {
    fn kind(&self) -> RightPanelTab {
        match self {
            Self::Panel { tab } => tab.clone(),
            Self::File { .. } => RightPanelTab::File,
            Self::Browser { .. } => RightPanelTab::Browser,
        }
    }
}

/// A browser tab's title (`surfaceTitle`): the page title, else the page's host, else Browser.
/// Chromium reports the URL as the title of a page without one; that counts as none.
#[must_use]
pub fn browser_tab_title(title: &str, url: &str) -> String {
    let title = title.trim();
    if !title.is_empty() && title != url.trim() {
        return title.to_owned();
    }
    url_host(url).map_or_else(|| "Browser".to_owned(), str::to_owned)
}

/// The host of an absolute URL with an authority, such as `localhost:3000`.
fn url_host(url: &str) -> Option<&str> {
    let (_, rest) = url.trim().split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit('@').next()?;
    (!host.is_empty()).then_some(host)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// Owners on one environment, by thread id.
    impl From<&str> for PanelOwner {
        fn from(thread: &str) -> Self {
            Self::new("env", thread.trim_start_matches("env:"))
        }
    }

    const FILES: PanelSurface = PanelSurface::Kind(RightPanelTab::Files);

    #[test]
    fn adding_browser_twice_opens_two_tabs() {
        let mut tabs = RightPanelTabs::default();
        let first = tabs.add(RightPanelTab::Browser);
        let second = tabs.add(RightPanelTab::Browser);
        assert_ne!(first, second);
        assert_eq!(tabs.tabs(), [first, second.clone()]);
        assert_eq!(tabs.active(), Some(&second));
        assert_eq!(tabs.browser_ids().count(), 2);
    }

    #[test]
    fn other_kinds_open_once() {
        let mut tabs = RightPanelTabs::default();
        tabs.add(RightPanelTab::Files);
        tabs.add(RightPanelTab::Files);
        assert_eq!(tabs.tabs(), [FILES]);
    }

    #[test]
    fn opening_browser_brings_back_the_last_shown_tab() {
        let mut tabs = RightPanelTabs::default();
        // No browser tab yet: the toggle makes one.
        let first = tabs.open(RightPanelTab::Browser);
        let second = tabs.add(RightPanelTab::Browser);
        tabs.activate(first.clone());
        tabs.open(RightPanelTab::Files);
        assert_eq!(tabs.open(RightPanelTab::Browser), first);
        assert_eq!(tabs.tabs().len(), 3);
        // The last-shown tab closed: the first open browser tab shows.
        tabs.close(&first);
        assert_eq!(tabs.open(RightPanelTab::Browser), second);
    }

    #[test]
    fn closing_the_last_shown_browser_falls_back_to_the_most_recent_one() {
        let mut tabs = RightPanelTabs::default();
        let a = tabs.add(RightPanelTab::Browser);
        let b = tabs.add(RightPanelTab::Browser);
        let c = tabs.add(RightPanelTab::Browser);
        // Shown in the order a, c, b; then Files covers them.
        for surface in [&a, &c, &b] {
            tabs.activate(surface.clone());
        }
        tabs.open(RightPanelTab::Files);
        tabs.close(&b);
        // `c` showed after `a`, so it comes back, not `a`, the first in the strip.
        assert_eq!(
            tabs.last_browser().map(PanelSurface::Browser),
            Some(c.clone())
        );
        assert_eq!(tabs.open(RightPanelTab::Browser), c);
    }

    #[test]
    fn a_background_tab_leaves_the_active_tab() {
        let mut tabs = RightPanelTabs::default();
        let page = tabs.add(RightPanelTab::Browser);
        let id = tabs.new_background_browser();
        assert_eq!(tabs.active(), Some(&page));
        assert_eq!(tabs.tabs().last(), Some(&PanelSurface::Browser(id)));
        // With nothing open, it shows.
        let mut empty = RightPanelTabs::default();
        let id = empty.new_background_browser();
        assert_eq!(empty.active(), Some(&PanelSurface::Browser(id)));
    }

    #[test]
    fn closing_the_active_tab_shows_the_one_at_its_place() {
        let mut tabs = RightPanelTabs::default();
        let a = tabs.add(RightPanelTab::Browser);
        let b = tabs.add(RightPanelTab::Browser);
        let c = tabs.add(RightPanelTab::Browser);
        tabs.activate(b.clone());
        let closed = tabs.close(&b);
        assert_eq!(
            closed,
            Some(ClosedTab {
                activated: Some(c.clone()),
                was_last: false
            })
        );
        // The last tab: the one before it shows.
        assert_eq!(tabs.close(&c).and_then(|c| c.activated), Some(a.clone()));
        // An inactive tab: the active one stays.
        tabs.add(RightPanelTab::Files);
        assert_eq!(tabs.close(&a).and_then(|c| c.activated), None);
        assert_eq!(tabs.active(), Some(&FILES));
        assert_eq!(
            tabs.close(&FILES),
            Some(ClosedTab {
                activated: None,
                was_last: true
            })
        );
        assert_eq!(tabs.active(), None);
        assert_eq!(tabs.close(&FILES), None);
    }

    #[test]
    fn browser_ids_are_never_reused() {
        let mut tabs = RightPanelTabs::default();
        let first = tabs.add(RightPanelTab::Browser);
        tabs.close(&first);
        assert_ne!(tabs.add(RightPanelTab::Browser), first);
    }

    #[test]
    fn each_thread_keeps_its_own_tabs_and_browser_ids_stay_unique() {
        let mut panels = ThreadPanels::default();
        let mut shown = ThreadPanel::default();
        assert!(panels.switch(Some("env:a".into()), &mut shown));
        let a1 = shown.tabs.add(RightPanelTab::Browser);
        let a2 = shown.tabs.add(RightPanelTab::Browser);
        shown.open = true;
        let a = shown.clone();
        // An agent opens a tab on a thread the user is not looking at.
        panels.prepare(&"env:c".into(), RightPanelTab::Browser, &mut shown.tabs);

        assert!(panels.switch(Some("env:b".into()), &mut shown));
        assert!(
            shown.tabs.tabs().is_empty() && !shown.open,
            "a new thread starts closed and empty"
        );
        let b1 = shown.tabs.add(RightPanelTab::Browser);
        assert!(
            ![&a1, &a2].contains(&&b1),
            "ids never repeat across threads"
        );

        assert!(panels.switch(Some("env:a".into()), &mut shown));
        assert_eq!((shown.tabs.tabs(), shown.open), (a.tabs.tabs(), a.open));
        assert!(!panels.switch(Some("env:a".into()), &mut shown));

        // The prepared tab waits for its thread to show.
        panels.switch(Some("env:c".into()), &mut shown);
        assert!(shown.open);
        let [c1] = shown.tabs.tabs() else {
            panic!("one prepared tab")
        };
        assert!(![&a1, &a2, &b1].contains(&c1));

        // Deleting a thread hands back its browsers to close.
        let forgotten: Vec<_> = panels
            .forget(&"env:b".into())
            .into_iter()
            .map(PanelSurface::Browser)
            .collect();
        assert_eq!(forgotten, [b1]);
        assert!(panels.forget(&"env:b".into()).is_empty());
    }

    #[test]
    fn a_parked_thread_shows_the_browser_tab_asked_for() {
        let mut panels = ThreadPanels::default();
        let mut shown = ThreadPanel::default();
        panels.switch(Some("env:a".into()), &mut shown);
        let PanelSurface::Browser(a1) = shown.tabs.add(RightPanelTab::Browser) else {
            panic!("a browser tab")
        };
        shown.tabs.add(RightPanelTab::Browser);
        panels.switch(Some("env:b".into()), &mut shown);

        // An agent names A's first tab, though A showed its second last.
        panels.prepare_browser(&"env:a".into(), a1, &mut shown.tabs);
        // A link on one of A's pages opens a tab behind it, then one in front.
        let behind = panels.open_parked_browser(&"env:a".into(), true, &mut shown.tabs);
        assert!(shown.tabs.tabs().is_empty(), "B's panel does not change");
        panels.switch(Some("env:a".into()), &mut shown);
        assert_eq!(shown.tabs.active(), Some(&PanelSurface::Browser(a1)));
        assert!(shown.tabs.browser_ids().any(|id| id == behind));

        panels.switch(Some("env:b".into()), &mut shown);
        let front = panels.open_parked_browser(&"env:a".into(), false, &mut shown.tabs);
        assert_ne!(front, behind, "ids never repeat");
        panels.switch(Some("env:a".into()), &mut shown);
        assert_eq!(shown.tabs.active(), Some(&PanelSurface::Browser(front)));
    }

    #[test]
    fn a_draft_keeps_its_panel_when_it_becomes_a_thread() {
        let mut panels = ThreadPanels::default();
        let mut shown = ThreadPanel::default();
        panels.switch(Some("env:draft".into()), &mut shown);
        shown.tabs.add(RightPanelTab::Files);
        panels.rename(&"env:draft".into(), "thread".into());
        assert_eq!(panels.owner(), Some(&"thread".into()));
        assert!(!panels.switch(Some("env:thread".into()), &mut shown));
        assert_eq!(shown.tabs.tabs(), [FILES]);
        // A parked draft moves too.
        panels.switch(Some("env:draft2".into()), &mut shown);
        shown.tabs.add(RightPanelTab::Diff);
        panels.switch(Some("env:thread".into()), &mut shown);
        panels.rename(&"env:draft2".into(), "thread2".into());
        panels.switch(Some("env:thread2".into()), &mut shown);
        assert_eq!(shown.tabs.tabs(), [PanelSurface::Kind(RightPanelTab::Diff)]);
    }

    #[test]
    fn each_thread_keeps_its_maximize_drawer_and_width() {
        let mut panels = ThreadPanels::default();
        let mut shown = ThreadPanel::default();
        panels.switch(Some("a".into()), &mut shown);
        shown.tabs.add(RightPanelTab::Database);
        shown.open = true;
        shown.maximized = true;
        shown.terminal_open = true;
        shown.width = Some(812.0);
        panels.switch(Some("b".into()), &mut shown);
        assert_eq!(
            shown,
            ThreadPanel::default(),
            "b starts with nothing of a's"
        );
        // Only a drawer: still kept.
        shown.terminal_open = true;
        panels.switch(Some("a".into()), &mut shown);
        assert!(shown.open && shown.maximized && shown.terminal_open);
        assert_eq!(shown.width, Some(812.0));
        assert_eq!(
            shown.tabs.active(),
            Some(&PanelSurface::Kind(RightPanelTab::Database))
        );
        panels.switch(Some("b".into()), &mut shown);
        assert!(shown.terminal_open && !shown.open);
    }

    #[test]
    fn closing_the_last_tab_keeps_the_width_maximize_and_drawer() {
        let mut panels = ThreadPanels::default();
        let mut shown = ThreadPanel::default();
        panels.switch(Some("a".into()), &mut shown);
        let files = shown.tabs.add(RightPanelTab::Files);
        shown.open = true;
        shown.width = Some(900.0);
        // The last tab closes, and so does the panel.
        shown.tabs.close(&files);
        shown.open = false;
        panels.switch(Some("b".into()), &mut shown);
        shown.width = Some(RIGHT_PANEL_DEFAULT_WIDTH);
        panels.switch(Some("a".into()), &mut shown);
        assert_eq!(shown.width, Some(900.0), "a dragged width is kept");
        assert_eq!(
            panels
                .save(&shown, |_| None)
                .threads
                .iter()
                .map(|t| t.owner.thread.as_str())
                .collect::<Vec<_>>(),
            ["a"],
            "and saved; b at the default width is not"
        );
        // Each of maximize and the drawer alone keeps the panel too.
        for (maximized, terminal_open) in [(true, false), (false, true)] {
            shown = ThreadPanel {
                maximized,
                terminal_open,
                ..ThreadPanel::default()
            };
            panels.switch(Some("c".into()), &mut shown);
            panels.switch(Some("a".into()), &mut shown);
            assert_eq!(
                (shown.maximized, shown.terminal_open),
                (maximized, terminal_open)
            );
        }
    }

    #[test]
    fn the_same_thread_id_on_two_environments_owns_two_panels() {
        let primary = PanelOwner::new("nick", "t");
        let linked = PanelOwner::new("mini", "t");
        let mut panels = ThreadPanels::default();
        let mut shown = ThreadPanel::default();
        panels.switch(Some(primary.clone()), &mut shown);
        shown.tabs.add(RightPanelTab::Files);
        panels.prepare(&linked, RightPanelTab::Database, &mut shown.tabs);
        assert_eq!(
            shown.tabs.tabs(),
            [PanelSurface::Kind(RightPanelTab::Files)],
            "the linked request left the primary panel alone"
        );
        let json = panels.save(&shown, |_| None).to_json();
        panels.switch(Some(linked.clone()), &mut shown);
        assert_eq!(
            shown.tabs.tabs(),
            [PanelSurface::Kind(RightPanelTab::Database)]
        );
        assert!(panels.forget(&primary).is_empty());
        let mut fresh = ThreadPanels::default();
        fresh.restore(
            SavedThreadPanels::from_json(&json).expect("this format"),
            &mut RightPanelTabs::default(),
        );
        let mut restored = ThreadPanel::default();
        fresh.switch(Some(primary), &mut restored);
        assert_eq!(
            restored.tabs.tabs(),
            [PanelSurface::Kind(RightPanelTab::Files)]
        );
    }

    #[test]
    fn an_orbit_document_tab_is_restored_by_reference_only() {
        let mut panels = ThreadPanels::default();
        let mut shown = ThreadPanel::default();
        panels.switch(Some("a".into()), &mut shown);
        let document = crate::OrbitDocumentRef::parse("orbit", "341").expect("a document");
        shown.tabs.activate(PanelSurface::File("src/lib.rs".into()));
        shown
            .tabs
            .activate(PanelSurface::OrbitDocument(document.clone()));
        assert_eq!(
            shown.tabs.active().map(PanelSurface::kind),
            Some(RightPanelTab::File)
        );
        assert_eq!(
            shown.tabs.active().and_then(PanelSurface::orbit_document),
            Some(&document)
        );
        assert_eq!(shown.tabs.active().and_then(PanelSurface::file_path), None);
        shown.open = true;
        let json = panels.save(&shown, |_| None).to_json();
        let saved = SavedThreadPanels::from_json(&json).expect("this format");
        let restore = |saved| {
            let mut fresh = ThreadPanels::default();
            fresh.restore(saved, &mut RightPanelTabs::default());
            let mut restored = ThreadPanel::default();
            fresh.switch(Some("a".into()), &mut restored);
            restored.tabs
        };
        // Dropping it would tell every other device that the user closed it.
        assert_eq!(restore(saved.clone()), shown.tabs);
        // A file an older build wrote names no document.
        let mut older = saved;
        older.threads[0].shared = None;
        let older = restore(older);
        assert_eq!(older.tabs(), [PanelSurface::File("src/lib.rs".into())]);
        assert_eq!(older.active(), None);
    }

    #[test]
    fn a_replacing_restore_takes_the_saved_panel_of_every_thread_the_shown_one_too() {
        let mut writer = ThreadPanels::default();
        let mut written = ThreadPanel::default();
        writer.switch(Some("a".into()), &mut written);
        written.tabs.add(RightPanelTab::Diff);
        written.open = true;
        let saved = writer.save(&written, |_| None);

        let mut panels = ThreadPanels::default();
        let mut shown = ThreadPanel::default();
        panels.switch(Some("a".into()), &mut shown);
        shown.tabs.add(RightPanelTab::Terminal);
        assert!(
            panels
                .restore(saved.clone(), &mut RightPanelTabs::default())
                .is_empty()
                && panels.owner().is_some(),
            "a plain restore leaves the shown thread alone"
        );
        // "b" is parked here but gone from the snapshot (its last tab closed during warm-up).
        panels.switch(Some("b".into()), &mut shown);
        shown.tabs.add(RightPanelTab::Terminal);
        shown.open = true;
        panels.switch(Some("a".into()), &mut shown);
        panels.restore_replacing(saved, &mut RightPanelTabs::default());
        assert_eq!(panels.owner(), None);
        panels.switch(Some("a".into()), &mut shown);
        assert_eq!(shown.tabs.tabs(), [PanelSurface::Kind(RightPanelTab::Diff)]);
        assert!(shown.open);
        let mut gone = ThreadPanel::default();
        panels.switch(None, &mut gone);
        panels.switch(Some("b".into()), &mut gone);
        assert!(
            gone.tabs.tabs().is_empty() && !gone.open,
            "an absent owner is dropped"
        );
    }

    /// A browser id names one tab: an address waiting for a restored tab never reaches one the
    /// shown thread opened, before the restore or after it.
    #[test]
    fn restored_browser_tabs_share_no_id_with_the_shown_thread() {
        let mut writer = ThreadPanels::default();
        let mut written = ThreadPanel::default();
        writer.switch(Some("a".into()), &mut written);
        written.tabs.new_browser();
        let saved = writer.save(&written, |_| Some("https://a.test/".to_owned()));

        for replacing in [false, true] {
            let mut panels = ThreadPanels::default();
            let mut shown = ThreadPanel::default();
            panels.switch(Some("b".into()), &mut shown);
            let before = shown.tabs.new_browser();
            let restored = if replacing {
                panels.restore_replacing(saved.clone(), &mut shown.tabs)
            } else {
                panels.restore(saved.clone(), &mut shown.tabs)
            };
            let after = shown.tabs.new_browser();
            let [(id, _)] = &restored[..] else {
                panic!("one saved browser tab, not {restored:?}");
            };
            assert!(![before, after].contains(id), "replacing: {replacing}");
        }
    }

    #[test]
    fn saved_panels_come_back_after_a_restart() {
        let mut panels = ThreadPanels::default();
        let mut shown = ThreadPanel::default();
        panels.switch(Some("a".into()), &mut shown);
        let page = shown.tabs.add(RightPanelTab::Browser);
        shown.tabs.activate(PanelSurface::File("src/lib.rs".into()));
        shown.tabs.add(RightPanelTab::Diff);
        shown.tabs.activate(page.clone());
        shown.open = true;
        shown.width = Some(700.0);
        // A background agent prepared c; b was only looked at.
        panels.prepare(&"c".into(), RightPanelTab::Database, &mut shown.tabs);
        panels.switch(Some("b".into()), &mut shown);
        panels.switch(Some("a".into()), &mut shown);
        let PanelSurface::Browser(page_id) = page else {
            panic!("a browser tab")
        };
        let json = panels
            .save(&shown, |id| {
                (id == page_id).then(|| "http://localhost:3000/".into())
            })
            .to_json();

        let saved = SavedThreadPanels::from_json(&json).expect("this format");
        assert_eq!(
            saved
                .threads
                .iter()
                .map(|t| t.owner.thread.as_str())
                .collect::<Vec<_>>(),
            ["a", "c"],
            "newest first; an untouched thread is not written"
        );
        let mut fresh = ThreadPanels::default();
        let addresses = fresh.restore(saved, &mut RightPanelTabs::default());
        let [(restored_id, url)] = addresses.as_slice() else {
            panic!("one browser tab to load")
        };
        assert_eq!(url, "http://localhost:3000/");
        let mut restored = ThreadPanel::default();
        fresh.switch(Some("a".into()), &mut restored);
        assert_eq!(
            restored.tabs.tabs(),
            [
                PanelSurface::Browser(*restored_id),
                PanelSurface::File("src/lib.rs".into()),
                PanelSurface::Kind(RightPanelTab::Diff),
            ]
        );
        assert_eq!(
            restored.tabs.active(),
            Some(&PanelSurface::Browser(*restored_id))
        );
        assert!(restored.open);
        assert_eq!(restored.width, Some(700.0));
        // New tabs never take a restored id.
        assert_ne!(
            restored.tabs.add(RightPanelTab::Browser),
            PanelSurface::Browser(*restored_id)
        );
        fresh.switch(Some("c".into()), &mut restored);
        assert!(restored.open);
        assert_eq!(
            restored.tabs.active(),
            Some(&PanelSurface::Kind(RightPanelTab::Database))
        );
    }

    #[test]
    fn saving_is_capped_and_forgetting_drops_a_thread() {
        let mut panels = ThreadPanels::default();
        let mut shown = ThreadPanel::default();
        for index in 0..=MAX_SAVED_THREAD_PANELS {
            panels.switch(Some(format!("t{index}").as_str().into()), &mut shown);
            shown.open = true;
        }
        let saved = panels.save(&shown, |_| None);
        assert_eq!(saved.threads.len(), MAX_SAVED_THREAD_PANELS);
        assert_eq!(
            saved.threads[0].owner.thread,
            format!("t{MAX_SAVED_THREAD_PANELS}")
        );
        assert!(
            saved.threads.iter().all(|t| t.owner.thread != "t0"),
            "oldest drops"
        );
        panels.forget(&"t1".into());
        assert!(
            panels
                .save(&shown, |_| None)
                .threads
                .iter()
                .all(|t| t.owner.thread != "t1")
        );
    }

    #[test]
    fn only_this_format_reads_and_it_keeps_the_primarys_id() {
        let mut panels = ThreadPanels::default();
        let mut shown = ThreadPanel::default();
        panels.switch(Some("a".into()), &mut shown);
        shown.tabs.add(RightPanelTab::Files);
        let mut saved = panels.save(&shown, |_| None);
        saved.primary_environment = Some("env-1".into());
        let read = SavedThreadPanels::from_json(&saved.to_json()).expect("this format");
        assert_eq!(read, saved);
        // Earlier versions' files (no version, owners as bare ids) and junk read as nothing.
        for other in [
            r#"{"threads":[{"owner":"a","open":true,"tabs":[{"kind":"panel","tab":"files"}],"active":0}]}"#,
            r#"{"threads":[{"owner":{"environment":"http://127.0.0.1:3773","thread":"a"}}]}"#,
            r#"{"version":99,"threads":[]}"#,
            "not json",
        ] {
            assert_eq!(SavedThreadPanels::from_json(other), None, "{other}");
        }
        // A thread this session already showed keeps its live panel.
        let mut fresh = ThreadPanels::default();
        let mut live = ThreadPanel::default();
        fresh.switch(Some("a".into()), &mut live);
        fresh.restore(read, &mut RightPanelTabs::default());
        assert!(live.tabs.tabs().is_empty());
    }

    #[test]
    fn browser_tabs_title_by_page_then_host() {
        assert_eq!(browser_tab_title(" Docs ", "https://a.dev/x"), "Docs");
        assert_eq!(
            browser_tab_title("", "http://user@localhost:3000/a?b"),
            "localhost:3000"
        );
        assert_eq!(browser_tab_title("", "about:blank"), "Browser");
        assert_eq!(browser_tab_title("about:blank", "about:blank"), "Browser");
        assert_eq!(
            browser_tab_title("localhost:3000/a", "http://localhost:3000/a"),
            "localhost:3000/a"
        );
        assert_eq!(browser_tab_title("", ""), "Browser");
    }

    #[test]
    fn all_addon_tabs_lists_each_thread_s_web_panels() {
        let mut panels = ThreadPanels::default();
        let mut shown = ThreadPanel::default();
        panels.switch(Some("a".into()), &mut shown);
        shown.tabs.add(RightPanelTab::Addon("orbit".to_owned()));
        shown.tabs.new_browser();
        panels.switch(Some("b".into()), &mut shown);
        shown.tabs.add(RightPanelTab::Files);
        shown.tabs.add(RightPanelTab::Addon("radar".to_owned()));

        let mut listed = panels.all_addon_tabs(&shown.tabs);
        listed.sort_by(|x, y| x.1.cmp(&y.1));
        assert_eq!(
            listed,
            vec![
                (PanelOwner::from("a"), "orbit".to_owned()),
                (PanelOwner::from("b"), "radar".to_owned()),
            ]
        );
    }

    #[test]
    fn saved_thread_panels_round_trips_addon_tabs_with_builtins() {
        let mut panels = ThreadPanels::default();
        let mut shown = ThreadPanel::default();
        panels.switch(Some("a".into()), &mut shown);
        shown.tabs.add(RightPanelTab::Files);
        let addon_surface = shown.tabs.add(RightPanelTab::Addon("api-addon".to_owned()));
        shown.open = true;

        let json = panels.save(&shown, |_| None).to_json();
        assert!(
            json.contains(r#""tab":"addon:api-addon""#),
            "addon tab serializes cleanly as addon:<id>: {json}"
        );
        let parsed = SavedThreadPanels::from_json(&json).expect("valid saved format");

        let mut restored = ThreadPanels::default();
        let mut restored_shown = ThreadPanel::default();
        restored.restore(parsed, &mut RightPanelTabs::default());
        restored.switch(Some("a".into()), &mut restored_shown);
        assert_eq!(restored_shown.tabs.active(), Some(&addon_surface));
        assert_eq!(
            restored_shown.tabs.tabs(),
            &[
                PanelSurface::Kind(RightPanelTab::Files),
                PanelSurface::Kind(RightPanelTab::Addon("api-addon".to_owned())),
            ]
        );
    }

    /// Every kind of tab is shared with a stable identity and safe fields only, and moves without
    /// losing the selection.
    #[test]
    fn thread_tabs_safe_projection_and_reorder() {
        const MARKER: &str = "synthetic-marker";
        let owner = PanelOwner::new("env", "t1");
        let mut panels = ThreadPanels::default();
        let mut shown = ThreadPanel::default();
        panels.switch(Some(owner.clone()), &mut shown);
        let tabs = &mut shown.tabs;
        assert_eq!(tabs.share(&owner), None, "an untouched panel says nothing");
        let mut opened = tabs.clone();
        opened.open(RightPanelTab::Files);
        for unsafe_owner in [
            PanelOwner::new("token=synthetic-marker", "t1"),
            PanelOwner::new("env", "apiKey1:synthetic-marker"),
            PanelOwner::new("env", "token%3Asynthetic-marker"),
            PanelOwner::new("env", "https://sam:synthetic-marker@example.test/"),
        ] {
            assert_eq!(opened.share(&unsafe_owner), None);
        }

        // Two browser tabs on one page stay two tabs.
        let page = Destination::url("https://example.test/list?page=2");
        let browser = |tabs: &mut RightPanelTabs| {
            tabs.new_browser();
            tabs.active_id().cloned().expect("a new tab shows")
        };
        let (first, second) = (browser(tabs), browser(tabs));
        for id in [&first, &second] {
            assert!(tabs.navigate(id, page.clone()));
        }
        assert_ne!(first, second);
        assert!(tabs.move_tab(&second, 0));
        assert_eq!(tabs.ids().collect::<Vec<_>>(), [&second, &first]);
        assert_eq!(
            tabs.active_id(),
            Some(&second),
            "the moved tab stays selected"
        );
        assert!(tabs.move_tab(&second, 99));
        assert_eq!(tabs.ids().collect::<Vec<_>>(), [&first, &second]);
        assert!(tabs.rename(&first, "Release list"));
        let gone = TabId::new("gone").expect("an id");
        assert!(!tabs.move_tab(&gone, 0) && !tabs.rename(&gone, "x") && !tabs.select(&gone));

        // Unsafe values leave the identity alone.
        for url in [
            "https://example.test/?access_token=synthetic-marker",
            "https://example.test/reset?reset%5Fkey=synthetic-marker",
            "https://example.test/console?apiKey1=synthetic-marker",
            "https://example.test/console?api%4Bey1=synthetic-marker",
            "https://example.test/sign-in?codeverifier=synthetic-marker",
            "http://localhost:5173/?bridge_hub=synthetic-marker",
            "https://example.test/run?query=SELECT%20synthetic-marker",
            "https://sam:synthetic-marker@example.test/",
        ] {
            let id = browser(tabs);
            assert!(tabs.navigate(&id, Destination::url(url)));
            assert!(tabs.rename(&id, &format!("Sign in: {url}")));
            assert_eq!((tabs.title(&id), tabs.destination(&id)), (None, None));
            tabs.close_id(&id);
            // A route an add-on shows is held to the same rules.
            let route = url.trim_start_matches("https://example.test");
            let route = route.trim_start_matches("http://localhost:5173");
            assert_eq!(Destination::route(route), None, "{route}");
        }
        let document = OrbitDocumentRef::new("orbit", 341).expect("a document");
        for surface in RightPanelTab::MENU_ORDER
            .into_iter()
            .filter(|tab| *tab != RightPanelTab::Browser)
            .chain(
                ["configured-later", MISSION_CONTROL_ADDON_ID]
                    .map(|id| RightPanelTab::Addon(id.into())),
            )
            .map(PanelSurface::Kind)
            .chain([
                PanelSurface::File("src/main.rs".into()),
                PanelSurface::File("/home/synthetic-marker/notes.md".into()),
                PanelSurface::OrbitDocument(document),
            ])
        {
            tabs.activate(surface);
        }
        let id = |name: &str| TabId::new(name).expect("an id");
        let file = tabs
            .shared_as(
                EnvironmentId::new("env").expect("an id"),
                ThreadId::new("t1").expect("an id"),
            )
            .tabs
            .into_iter()
            .find(|tab| tab.destination == Destination::file("src/main.rs", None))
            .expect("the file is shared")
            .id;
        assert!(tabs.navigate(&file, Destination::file("src/main.rs", Some(42))));
        assert!(!tabs.navigate(&file, Destination::file("src/lib.rs", None)));
        assert!(tabs.navigate(
            &id("addon:orbit"),
            Destination::route("/#/pull-requests/github.com/acme/app/7")
        ));
        assert!(tabs.navigate(&id("terminal"), Destination::terminal("term-1")));
        let addon = id("addon:configured-later");
        assert!(!tabs.navigate(&addon, page), "an add-on shows no web page");
        assert!(tabs.navigate(&addon, Destination::route("/runs?view=failed")));
        assert!(tabs.navigate(&addon, Destination::route("/runs?token=synthetic-marker")));
        assert_eq!(tabs.destination(&addon), None);
        assert!(tabs.navigate(&addon, Destination::route("/runs?view=failed")));
        assert!(tabs.select(&first));

        let shared = shown.tabs.share(&owner).expect("the thread is shared");
        shared.check().expect("what is shared is valid");
        assert_eq!(shared.selected.as_ref(), Some(&first));
        let json = serde_json::to_string(&shared).expect("json");
        assert!(!json.contains(MARKER), "{json}");
        let kinds: Vec<_> = shared.tabs.iter().map(|tab| tab.kind.name()).collect();
        assert_eq!(
            kinds,
            [
                "browser",
                "browser",
                "database",
                "terminal",
                "files",
                "diff",
                "device",
                "addon:configured-later",
                "addon:orbit",
                "file",
                "file",
                "file",
            ]
        );
        assert!(
            shared
                .tabs
                .iter()
                .any(|tab| { tab.destination == Destination::file("src/main.rs", Some(42)) })
        );

        // Another device opens the same tabs, and a restart of this one keeps them.
        let mut other = ThreadPanels::default();
        let mut elsewhere = ThreadPanel::default();
        let adopted = other.adopt(None, &shared, &mut elsewhere.tabs, |_| false);
        assert_eq!(adopted.navigated.len(), 7);
        assert!(elsewhere.tabs.tabs().is_empty(), "it is not shown");
        assert_eq!(other.share(&elsewhere.tabs), std::slice::from_ref(&shared));
        let saved = panels.save(&shown, |_| Some("https://example.test/raw".into()));
        let saved = SavedThreadPanels::from_json(&saved.to_json()).expect("this format");
        let mut restarted = ThreadPanels::default();
        restarted.restore(saved, &mut RightPanelTabs::default());
        assert_eq!(restarted.share(&RightPanelTabs::default()), [shared]);
    }

    /// Adopting a merge keeps what the user did meanwhile, and closing the last tab is remembered
    /// until other devices have heard of it.
    #[test]
    fn thread_tabs_adopt_keeps_later_changes_and_remembers_an_emptied_panel() {
        let owner = PanelOwner::new("env", "t1");
        let mut panels = ThreadPanels::default();
        let mut shown = ThreadPanel::default();
        panels.switch(Some(owner.clone()), &mut shown);
        shown.tabs.open(RightPanelTab::Files);
        shown.tabs.open(RightPanelTab::Diff);
        let sent = shown.tabs.share(&owner).expect("shared");
        // Another device closed Diff and opened Device; here the user opens Terminal meanwhile.
        let mut other = shown.tabs.clone();
        other.close(&PanelSurface::Kind(RightPanelTab::Diff));
        other.open(RightPanelTab::Device);
        let theirs = other.share(&owner).expect("shared");
        let result = merge_thread_tabs(Some(&sent), &theirs, Some(&sent));
        shown.tabs.open(RightPanelTab::Terminal);
        let adopted = panels.adopt(Some(&sent), &result, &mut shown.tabs, |_| false);
        assert_eq!(adopted.closed, [PanelSurface::Kind(RightPanelTab::Diff)]);
        assert_eq!(
            shown.tabs.tabs(),
            [
                RightPanelTab::Files,
                RightPanelTab::Terminal,
                RightPanelTab::Device
            ]
            .map(PanelSurface::Kind)
        );
        assert_eq!(
            shown.tabs.active(),
            Some(&PanelSurface::Kind(RightPanelTab::Terminal)),
            "the user's own selection stays"
        );

        // An agent changes a thread the same way whether it shows or not.
        let files = TabId::new("files").expect("an id");
        let to_end = |tabs: &mut RightPanelTabs| tabs.move_tab(&files, 9);
        assert!(panels.change_tabs(&owner, &mut shown.tabs, to_end));
        panels.switch(None, &mut shown);
        assert!(panels.change_tabs(&owner, &mut shown.tabs, |tabs| {
            tabs.rename(&files, "Project")
        }));
        let parked = panels.share(&shown.tabs).remove(0);
        let last = parked.tabs.last().expect("a tab");
        assert_eq!((&last.id, &last.title), (&files, &Title::new("Project")));
        for tab in &parked.tabs {
            panels.change_tabs(&owner, &mut shown.tabs, |tabs| tabs.close_id(&tab.id));
        }
        let saved = panels.save(&shown, |_| None);
        let mut restarted = ThreadPanels::default();
        restarted.restore(saved, &mut RightPanelTabs::default());
        let shared = restarted.share(&RightPanelTabs::default());
        assert_eq!(shared.len(), 1);
        assert!(shared[0].tabs.is_empty());
    }

    /// A tab with unsaved work outlives a close made elsewhere, on this device only. A tab another
    /// device opened counts as unused here until someone opens it, restarts included.
    #[test]
    fn thread_tabs_keep_unsaved_work_here_and_remember_what_arrived() {
        let owner = PanelOwner::new("env", "t1");
        let mut panels = ThreadPanels::default();
        let mut shown = ThreadPanel::default();
        let page = PanelSurface::Browser(shown.tabs.new_browser());
        shown.tabs.open(RightPanelTab::Files);
        let sent = shown.tabs.share(&owner).expect("shared");
        let mut there = shown.tabs.clone();
        there.close(&page);
        there.open(RightPanelTab::Terminal);
        let theirs = there.share(&owner).expect("shared");
        let result = merge_thread_tabs(Some(&sent), &theirs, Some(&sent));

        let mut typing = shown.tabs.clone();
        typing.activate(page.clone());
        let sent = typing.share(&owner).expect("shared");
        let adopted = typing.adopt(Some(&sent), &result, |surface| *surface == page);
        assert!(adopted.closed.is_empty());
        assert_eq!(typing.active(), Some(&page), "it still shows");
        let shared = typing.share(&owner).expect("shared");
        assert_eq!(shared.tabs, result.tabs, "it is closed everywhere else");
        let again = typing.adopt(Some(&shared), &result, |_| false);
        assert!(again.closed.is_empty(), "a repeated update closes nothing");
        assert_eq!(
            typing.close(&page).map(|closed| closed.was_last),
            Some(false)
        );
        assert_eq!(typing.share(&owner).expect("shared").tabs, result.tabs);

        // A panel that had no tabs opens with them; the terminal waits to be used.
        panels.adopt(None, &result, &mut RightPanelTabs::default(), |_| false);
        let terminal = TabId::new("terminal").expect("an id");
        let saved = panels.save(&ThreadPanel::default(), |_| None);
        let saved = SavedThreadPanels::from_json(&saved.to_json()).expect("this format");
        let mut restarted = ThreadPanels::default();
        restarted.restore(saved, &mut RightPanelTabs::default());
        let mut shown = ThreadPanel::default();
        restarted.switch(Some(owner), &mut shown);
        assert!(shown.open && shown.tabs.arrived(&terminal));
        shown
            .tabs
            .activate(PanelSurface::Kind(RightPanelTab::Terminal));
        assert!(shown.tabs.arrived(&terminal), "looking at it opens nothing");
        shown.tabs.open(RightPanelTab::Terminal);
        assert!(!shown.tabs.arrived(&terminal));
    }

    /// A browser tab comes back where it was last known to be, not where its lost page was. A tab at
    /// an address that is not safe to share comes back there, on this device alone.
    #[test]
    fn thread_tabs_restore_browsers_where_they_point() {
        let owner = PanelOwner::new("env", "t1");
        let mut panels = ThreadPanels::default();
        let mut shown = ThreadPanel::default();
        panels.switch(Some(owner), &mut shown);
        let secret = "https://example.test/?token=synthetic-marker";
        let moved = "https://example.test/moved";
        for place in [moved, secret] {
            shown.tabs.new_browser();
            let id = shown.tabs.active_id().cloned().expect("it shows");
            shown.tabs.navigate(&id, Destination::url(place));
        }
        shown.tabs.new_browser();
        let pages = [Some("https://example.test/form"), Some(secret), None];
        let page = |id: BrowserTabId| pages[usize::try_from(id - 1).expect("small")];
        let saved = panels.save(&shown, |id| page(id).map(str::to_owned));
        let saved = SavedThreadPanels::from_json(&saved.to_json()).expect("this format");
        let addresses = ThreadPanels::default().restore(saved, &mut RightPanelTabs::default());
        let addresses: Vec<_> = addresses.iter().map(|(_, url)| url.as_str()).collect();
        assert_eq!(addresses, [moved, secret]);
    }

    /// A tab that stayed for its unsaved work goes once it may, shown or not. What shows on the other
    /// devices shows then, not its neighbour. A tab that is open elsewhere is not let go.
    #[test]
    fn thread_tabs_release_a_kept_tab() {
        let owner = PanelOwner::new("env", "t1");
        let last = PanelSurface::Kind(RightPanelTab::Database);
        for parked in [false, true] {
            let mut panels = ThreadPanels::default();
            let mut shown = ThreadPanel::default();
            panels.switch(Some(owner.clone()), &mut shown);
            shown.open = true;
            for tab in [
                RightPanelTab::Files,
                RightPanelTab::Diff,
                RightPanelTab::Database,
            ] {
                shown.tabs.activate(PanelSurface::Kind(tab));
            }
            let id = |tabs: &RightPanelTabs, tab| {
                tabs.id_of(&PanelSurface::Kind(tab)).cloned().expect("open")
            };
            let files = id(&shown.tabs, RightPanelTab::Files);
            let kept = id(&shown.tabs, RightPanelTab::Database);
            if parked {
                panels.switch(Some(PanelOwner::new("env", "t2")), &mut shown);
            }
            assert!(!panels.release(&owner, &last, Some(&files), &mut shown.tabs));
            let tabs = panels.tabs_mut(&owner, &mut shown.tabs).expect("a thread");
            tabs.keep(&kept);
            assert!(panels.release(&owner, &last, Some(&files), &mut shown.tabs));
            let tabs = panels.tabs(&owner, &shown.tabs).expect("a thread");
            assert_eq!(tabs.tabs().len(), 2);
            assert_eq!(tabs.active_id(), Some(&files), "parked: {parked}");
        }
    }

    /// When another device closes the tab in front of it, a terminal that shows was not asked for
    /// here, even when an agent had prepared one that never showed. Asking for it afterwards counts.
    #[test]
    fn thread_tabs_a_close_elsewhere_asks_for_no_terminal() {
        let owner = PanelOwner::new("env", "t1");
        let terminal = PanelSurface::Kind(RightPanelTab::Terminal);
        for parked in [false, true] {
            let case = format!("parked: {parked}");
            let mut panels = ThreadPanels::default();
            let mut shown = ThreadPanel::default();
            panels.switch(Some(PanelOwner::new("env", "t2")), &mut shown);
            panels.prepare(&owner, RightPanelTab::Terminal, &mut shown.tabs);
            panels.prepare(&owner, RightPanelTab::Diff, &mut shown.tabs);
            if !parked {
                panels.switch(Some(owner.clone()), &mut shown);
            }
            let tabs = panels.tabs(&owner, &shown.tabs).expect("a thread");
            assert!(tabs.terminal_asked().is_some(), "prepared, never shown");
            let sent = tabs.share(&owner).expect("shared");
            let mut result = sent.clone();
            result.closed = vec![result.tabs.pop().expect("the Diff").id];
            result.selected = Some(result.tabs[0].id.clone());
            panels.adopt(Some(&sent), &result, &mut shown.tabs, |_| false);
            let tabs = panels.tabs_mut(&owner, &mut shown.tabs).expect("a thread");
            assert_eq!(tabs.tabs(), std::slice::from_ref(&terminal), "{case}");
            assert_eq!(tabs.active(), Some(&terminal), "{case}");
            assert_eq!(tabs.terminal_asked(), None, "{case}");
            tabs.open(RightPanelTab::Terminal);
            assert!(tabs.terminal_asked().is_some(), "{case}");
        }
    }

    /// A file whose path stayed on the device that opened it is one tab here, before and after the
    /// same file is opened by its path, through further merges and a restart, and closes as one.
    #[test]
    fn thread_tabs_open_a_file_in_its_own_placeholder() {
        let owner = PanelOwner::new("env", "t1");
        let [report, other] =
            ["/tmp/report.md", "/tmp/other.md"].map(|p| PanelSurface::File(p.into()));
        let mut theirs = RightPanelTabs::default();
        theirs.activate(report.clone());
        theirs.activate(other);
        let sent = theirs.share(&owner).expect("shared");
        assert!(sent.tabs.iter().all(|tab| tab.destination.is_none()));
        let [id, behind] = [0, 1].map(|at| sent.tabs[at].id.clone());

        let mut panels = ThreadPanels::default();
        let mut shown = ThreadPanel::default();
        panels.switch(Some(owner.clone()), &mut shown);
        panels.adopt(None, &sent, &mut shown.tabs, |_| false);
        let placeholder = PanelSurface::Kind(RightPanelTab::File);
        assert_eq!(
            shown.tabs.tabs(),
            [placeholder.clone(), placeholder.clone()]
        );
        shown.tabs.activate(report.clone());
        let one = [report.clone(), placeholder.clone()];
        assert_eq!(shown.tabs.tabs(), one);
        assert_eq!(shown.tabs.active_id(), Some(&id));
        let mine = shown.tabs.share(&owner).expect("shared");
        assert_eq!(mine.tabs, sent.tabs, "nothing but the selection changed");
        panels.adopt(Some(&mine), &mine, &mut shown.tabs, |_| false);
        assert_eq!(shown.tabs.tabs(), one);

        let saved = panels.save(&shown, |_| None);
        let saved = SavedThreadPanels::from_json(&saved.to_json()).expect("this format");
        let mut panels = ThreadPanels::default();
        let mut shown = ThreadPanel::default();
        panels.restore(saved, &mut shown.tabs);
        panels.switch(Some(owner), &mut shown);
        assert_eq!(shown.tabs.tabs(), one);
        assert_eq!(shown.tabs.ids().collect::<Vec<_>>(), [&id, &behind]);
        shown.tabs.close(&report);
        assert_eq!(shown.tabs.tabs(), [placeholder]);
        assert_eq!(shown.tabs.active_id(), Some(&behind));
    }

    /// Two documents and a file keep their own tabs through a save, the older-tab rewrite every
    /// launch and handover runs, and a restore.
    #[test]
    fn thread_tabs_keep_each_document_through_a_normalized_restart() {
        let owner = PanelOwner::new("env", "t1");
        let mut panels = ThreadPanels::default();
        let mut shown = ThreadPanel::default();
        panels.switch(Some(owner.clone()), &mut shown);
        let document = |entry| {
            PanelSurface::OrbitDocument(OrbitDocumentRef::new("orbit", entry).expect("a document"))
        };
        shown.tabs.activate(document(1));
        shown.tabs.activate(document(2));
        shown
            .tabs
            .activate(PanelSurface::File("src/main.rs".into()));
        shown.tabs.activate(document(2));
        let shared = shown.tabs.share(&owner).expect("shared");
        let restart = |saved: SavedThreadPanels| {
            let mut saved = SavedThreadPanels::from_json(&saved.to_json()).expect("this format");
            normalize_retired_panel_tabs(&mut saved);
            let mut restarted = ThreadPanels::default();
            restarted.restore(saved, &mut RightPanelTabs::default());
            let mut shown = ThreadPanel::default();
            restarted.switch(Some(owner.clone()), &mut shown);
            shown.tabs
        };
        let saved = panels.save(&shown, |_| None);
        let restored = restart(saved.clone());
        assert_eq!(restored, shown.tabs);
        let after = restored.share(&owner).expect("shared");
        assert_eq!(merge_thread_tabs(Some(&shared), &after, None), shared);

        // An older build's save names no documents, so only the file comes back.
        let mut older = saved;
        older.threads[0].shared = None;
        let older = restart(older);
        assert_eq!(older.tabs(), [PanelSurface::File("src/main.rs".into())]);
        assert_eq!(older.active(), None);

        // A build from before Mission Control showed pull requests saved its tab among them. It
        // comes back once, on its pull request, and further restarts change nothing.
        let json = legacy_file(
            &["file", "pull-requests", "file", "file", "terminal"],
            &json!([
                {"id": "document:1", "kind": "file",
                 "destination": {"type": "document", "project": "orbit", "entry": 1}},
                {"id": "pull-requests", "kind": "pull-requests",
                 "destination": {"type": "pullRequest", "host": "github.com",
                                 "repository": "acme/app", "number": 7}},
                {"id": "document:2", "kind": "file",
                 "destination": {"type": "document", "project": "orbit", "entry": 2}},
                {"id": "file:3", "kind": "file"},
                {"id": "terminal", "kind": "terminal",
                 "destination": {"type": "terminal", "terminalId": "term-1"}},
            ]),
            1,
        );
        let mut tabs = restart(SavedThreadPanels::from_json(&json).expect("this format"));
        let mission_control =
            PanelSurface::Kind(RightPanelTab::Addon(MISSION_CONTROL_ADDON_ID.to_owned()));
        for round in 0..3 {
            assert_eq!(
                tabs.tabs(),
                [
                    document(1),
                    mission_control.clone(),
                    document(2),
                    PanelSurface::Kind(RightPanelTab::File),
                    PanelSurface::Kind(RightPanelTab::Terminal),
                ],
                "restart {round}"
            );
            assert_eq!(tabs.active(), Some(&mission_control), "restart {round}");
            let id = tabs.id_of(&mission_control).expect("open");
            assert_eq!(
                tabs.destination(id),
                Destination::route("/#/pull-requests/github.com/acme/app/7").as_ref()
            );
            let mut panels = ThreadPanels::default();
            let mut shown = ThreadPanel::default();
            panels.switch(Some(owner.clone()), &mut shown);
            shown.tabs = tabs.clone();
            let saved = panels.save(&shown, |_| None);
            assert!(!saved.to_json().contains("pull-requests\""), "{round}");
            tabs = restart(saved);
        }
    }

    /// A saved file of an older build: thread `env:t1` with `kinds` as its tabs, `shared` as their
    /// shared form and tab `active` showing.
    fn legacy_file(kinds: &[&str], shared: &serde_json::Value, active: usize) -> String {
        let tabs: Vec<_> = kinds
            .iter()
            .map(|kind| json!({"kind": "panel", "tab": kind}))
            .collect();
        json!({"version": 1, "threads": [{
            "owner": PanelOwner::new("env", "t1"), "open": true, "tabs": tabs, "active": active,
            "shared": {"environmentId": "env", "threadId": "t1", "tabs": shared,
                       "selected": shared[active]["id"]},
        }]})
        .to_string()
    }

    /// Every form an older build saved a pull request tab in comes back as the one Mission Control
    /// tab, on the pull request that showed. A task stays where it was while the pull request was
    /// behind it, an inbox names nothing, and the tabs around it are untouched.
    #[test]
    fn legacy_pr_tab_restore() {
        let pull = |kind: &str, number: u64| {
            json!({"id": kind, "kind": kind, "destination": {"type": "pullRequest",
                   "host": "github.com", "repository": "acme/app", "number": number}})
        };
        let files = json!({"id": "files", "kind": "files"});
        let task = json!({"id": "addon:orbit", "kind": "addon:orbit",
                          "destination": {"type": "route", "route": "/#/tasks/42"}});
        let retired_addon = json!({"id": "addon:pull-request-addon",
                                   "kind": "addon:pull-request-addon"});
        let inbox = json!({"id": "pull-requests", "kind": "pull-requests"});
        let nested = json!({"id": "pull-requests", "kind": "pull-requests",
            "destination": {"type": "pullRequest", "host": "gitlab.com",
                            "repository": "group/team/app", "number": 3}});
        let seven = Some("/#/pull-requests/github.com/acme/app/7");
        let tasks = Some("/#/tasks/42");
        // The saved surfaces, their shared form, the tab that shows, and where it leads.
        let cases = [
            (
                vec!["pull-requests", "files"],
                json!([pull("pull-requests", 7), files]),
                0,
                seven,
            ),
            // The oldest build's name, which was never shared under it.
            (
                vec!["pull-request", "files"],
                json!([pull("pull-requests", 7), files]),
                1,
                seven,
            ),
            (
                vec!["addon:pull-request-addon", "files"],
                json!([retired_addon, files]),
                0,
                None,
            ),
            (
                vec!["pull-requests", "files"],
                json!([inbox, files]),
                0,
                None,
            ),
            (
                vec!["pull-requests", "files"],
                json!([nested, files]),
                0,
                None,
            ),
            // Next to Mission Control: what showed wins, else the task stays.
            (
                vec!["addon:orbit", "files", "pull-requests"],
                json!([task, files, pull("pull-requests", 7)]),
                2,
                seven,
            ),
            (
                vec!["addon:orbit", "files", "pull-requests"],
                json!([task, files, pull("pull-requests", 7)]),
                1,
                tasks,
            ),
            (
                vec!["pull-requests", "files", "addon:orbit"],
                json!([inbox, files, task]),
                0,
                tasks,
            ),
            // All of them at once.
            (
                vec![
                    "pull-request",
                    "pull-requests",
                    "addon:pull-request-addon",
                    "files",
                ],
                json!([pull("pull-requests", 7), retired_addon, files]),
                0,
                seven,
            ),
        ];
        let owner = PanelOwner::new("env", "t1");
        let surface = PanelSurface::Kind(RightPanelTab::Addon(MISSION_CONTROL_ADDON_ID.to_owned()));
        for (kinds, shared, active, leads) in cases {
            let case = format!("{kinds:?}, {active} shows");
            let mut json = legacy_file(
                &kinds,
                &shared,
                active.min(shared.as_array().map_or(0, Vec::len) - 1),
            );
            for restart in 0..3 {
                let mut saved = SavedThreadPanels::from_json(&json).expect("this format");
                normalize_retired_panel_tabs(&mut saved);
                let mut panels = ThreadPanels::default();
                panels.restore(saved, &mut RightPanelTabs::default());
                let mut shown = ThreadPanel::default();
                panels.switch(Some(owner.clone()), &mut shown);
                let tabs = &shown.tabs;
                let mission_control = tabs.tabs().iter().filter(|tab| **tab == surface).count();
                assert_eq!(
                    (tabs.tabs().len(), mission_control),
                    (2, 1),
                    "{case}, {restart}"
                );
                let files = PanelSurface::Kind(RightPanelTab::Files);
                assert!(tabs.tabs().contains(&files), "{case}, {restart}");
                let shows = if kinds[active] == "files" {
                    &files
                } else {
                    &surface
                };
                assert_eq!(tabs.active(), Some(shows), "{case}, {restart}");
                let id = tabs.id_of(&surface).expect("open");
                assert_eq!(
                    id.as_str(),
                    "addon:orbit",
                    "{case}: the id every device gives it"
                );
                assert_eq!(
                    tabs.destination(id),
                    leads.and_then(Destination::route).as_ref(),
                    "{case}, {restart}"
                );
                json = panels.save(&shown, |_| None).to_json();
                assert!(!json.contains("pull-request\"") && !json.contains("pull-requests\""));
                assert!(
                    !json.contains("pull-request-addon"),
                    "{case}: not written again"
                );
            }
        }
    }

    /// A retired tab that no one used here yet still counts as unused, unless Mission Control's own
    /// tab was used.
    #[test]
    fn legacy_pr_tab_restore_keeps_what_nobody_used() {
        let shared = json!([{"id": "pull-requests", "kind": "pull-requests"},
                            {"id": "addon:orbit", "kind": "addon:orbit"}]);
        for (arrived, unused) in [
            (vec!["pull-requests"], false),
            (vec!["pull-requests", "addon:orbit"], true),
        ] {
            let json = legacy_file(&["pull-requests", "addon:orbit"], &shared, 0);
            let mut saved = SavedThreadPanels::from_json(&json).expect("this format");
            saved.threads[0].arrived = arrived.iter().filter_map(|id| TabId::new(id)).collect();
            normalize_retired_panel_tabs(&mut saved);
            let ids: Vec<_> = saved.threads[0].arrived.iter().map(TabId::as_str).collect();
            assert_eq!(ids, if unused { vec!["addon:orbit"] } else { vec![] });
        }
    }

    /// Closing the only tab while another device opens one behind it leaves that one, selected.
    #[test]
    fn thread_tabs_select_what_a_last_tab_close_leaves() {
        let owner = PanelOwner::new("env", "t1");
        let mut here = RightPanelTabs::default();
        here.open(RightPanelTab::Files);
        let base = here.share(&owner).expect("shared");
        let mut there = here.clone();
        there.close(&PanelSurface::Kind(RightPanelTab::Files));
        let remote = merge_thread_tabs(Some(&base), &there.share(&owner).expect("shared"), None);
        assert_eq!((remote.tabs.len(), &remote.selected), (0, &None));

        here.new_background_browser();
        let sent = here.share(&owner).expect("shared");
        assert_eq!(
            sent.selected, base.selected,
            "it opened behind the shown tab"
        );
        let result = merge_thread_tabs(Some(&base), &sent, Some(&remote));
        here.adopt(Some(&sent), &result, |_| false);
        there.adopt(there.share(&owner).as_ref(), &result, |_| false);
        for tabs in [here, there] {
            assert_eq!(tabs.tabs().len(), 1);
            assert_eq!(tabs.active(), tabs.tabs().first());
            assert!(matches!(tabs.active(), Some(PanelSurface::Browser(_))));
        }
    }
}
