//! Every thread's right-panel tabs shared with the user's other Macs, through the Orbit profile's
//! `threadTabs` section. The merge rules, the safety rules and the push are the shared core's
//! ([`ThreadTabsSync`], `conn_state::thread_tabs`); this file decides when to share, and what a
//! change made elsewhere does here.
//!
//! - A change here goes out a moment later. A change elsewhere arrives with the profile read that
//!   its notice, a reconnect or a launch starts. One push runs at a time, and a read that lands
//!   meanwhile waits for it.
//! - A change made elsewhere never shows another thread, opens the shown panel or takes the
//!   keyboard. It starts no shell and closes no page that holds typed text.
//! - A page that only followed another Mac says nothing about where it ended up until someone uses
//!   it here, so redirects and late callbacks never travel back. A page used on both Macs tells
//!   only what changed in it here.
//! - Tabs and their pages belong to one profile. Binding another one puts its own in place and keeps
//!   these.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use conn_desktop::orbit::{
    OrbitProfileClient, OrbitProfileSettings, ProfileError, ProfileResult, ThreadTabsMerge,
    ThreadTabsSync,
};
use conn_panel_browser::page_use::PageNote;
use conn_state::thread_tabs::{Destination, TabId, ThreadTabs};
use conn_state::{
    BrowserTabId, PanelOwner, PanelSurface, RightPanelTab, RightPanelTabs, ThreadPanels,
};
use gpui_kit::{Context, Task};

use super::ConnMacApp;
use super::thread_panels::UNKNOWN_PRIMARY;
use crate::panels::terminal_target::{DEFAULT_TERMINAL_ID, TerminalStart};

/// How long after a change it is shared, so a burst goes out once.
const SHARE_DELAY: Duration = Duration::from_secs(1);
/// How long after a change of only a page's title: some pages count in theirs.
const TITLE_SHARE_DELAY: Duration = Duration::from_secs(5);
/// How long a push the Hub could not take waits. A reconnect shares at once.
const SHARE_RETRY_DELAY: Duration = Duration::from_secs(30);

/// One profile's tabs while another profile is bound. Their pages stay as they were.
#[derive(Debug, Default)]
pub(super) struct ProfileTabs {
    pub(super) panels: ThreadPanels,
    pub(super) sync: ThreadTabsSync,
}

/// What this Mac shared, and what it still has to.
#[derive(Default)]
pub(super) struct TabSync {
    /// The profile `ConnMacApp::thread_panels` belongs to; `None` before a first profile.
    pub(super) profile: Option<i64>,
    pub(super) sync: ThreadTabsSync,
    /// The other profiles' tabs.
    pub(super) others: BTreeMap<i64, ProfileTabs>,
    /// The first profile this Mac bound. Its add-on pages keep the keys they had before.
    pub(super) first_profile: Option<i64>,
    /// What each browser page showed when it was last looked at. Only what changed since is a
    /// change made here: another Mac's title stands over a page that still shows its own.
    noted: HashMap<BrowserTabId, PageNote>,
    /// Browser tabs whose title another Mac changed last.
    retitled: HashSet<(PanelOwner, TabId)>,
    /// The profile's settings as last read or written. Nothing is shared before they were read.
    latest: Option<OrbitProfileSettings>,
    /// A read that waits for the push that runs, or for an update handover to end.
    waiting: Option<OrbitProfileSettings>,
    pushing: bool,
    /// A change came while a push ran.
    changed: bool,
    scheduled: Option<(Duration, Task<()>)>,
    /// The Hub tests share through in place of the live one.
    #[cfg(test)]
    client: Option<OrbitProfileClient>,
}

impl TabSync {
    /// The state a panels file holds, for the tabs restored from it.
    pub(super) fn restore(
        &mut self,
        profile: Option<i64>,
        first_profile: Option<i64>,
        sync: ThreadTabsSync,
        others: BTreeMap<i64, ProfileTabs>,
    ) {
        self.first_profile = first_profile.or(profile);
        self.profile = profile;
        self.sync = sync;
        self.others = others;
        self.latest = None;
    }

    /// What tells the bound profile's add-on pages from the other profiles'.
    pub(super) fn page_scope(&self) -> Option<i64> {
        self.profile.filter(|_| self.profile != self.first_profile)
    }

    /// Keeps `read` until it can be applied, unless a newer one of that profile waits already.
    fn wait(&mut self, read: OrbitProfileSettings) {
        let older = self
            .waiting
            .as_ref()
            .is_some_and(|w| w.profile_id == read.profile_id && w.version > read.version);
        if !older {
            self.waiting = Some(read);
        }
    }
}

impl TabSync {
    /// What browser tab `id` of thread `owner` has to say, its page showing `note`: where the page
    /// went and its title, when someone moved it here since it was last looked at.
    fn note(
        &mut self,
        owner: &PanelOwner,
        id: &TabId,
        browser: BrowserTabId,
        note: Option<PageNote>,
    ) -> Option<(Option<Destination>, Option<String>)> {
        let Some(note) = note else {
            self.noted.remove(&browser);
            return None;
        };
        let last = self.noted.insert(browser, note.clone());
        let same = last.as_ref().is_some_and(|last| {
            (&last.url, &last.title, last.asked) == (&note.url, &note.title, note.asked)
        });
        if same {
            return None;
        }
        // The page's own title is news again, unless this is just the first look at it.
        if note.used || last.is_some_and(|last| last.title != note.title) {
            self.retitled.remove(&(owner.clone(), id.clone()));
        }
        note.used
            .then(|| (Destination::url(&note.url), Some(note.title)))
    }
}

/// Whether this process alone owns the user's tabs: during an update handover only one may share.
fn may_sync() -> bool {
    crate::handover::saves_allowed() && !crate::handover::outgoing_alive()
}

/// Whether the same push could succeed later without a change here or a newer profile read.
pub(super) fn worth_retrying(error: &ProfileError) -> bool {
    match error {
        ProfileError::Unreachable(_) | ProfileError::VersionConflict => true,
        ProfileError::Hub { status, .. } => *status >= 500,
        _ => false,
    }
}

impl ConnMacApp {
    /// Every thread's tabs as the profile may hold them. A draft is only on this Mac, and a server
    /// that never said who it is names no environment another Mac could find.
    fn local_tabs(&self) -> Vec<ThreadTabs> {
        self.thread_panels
            .share(&self.right_panel_tabs)
            .into_iter()
            .filter(|thread| self.is_shared_thread(thread))
            .collect()
    }

    fn is_shared_thread(&self, thread: &ThreadTabs) -> bool {
        thread.environment_id.as_str() != UNKNOWN_PRIMARY
            && self.draft_session(thread.thread_id.as_str()).is_none()
    }

    /// The saved state restored for the tabs this Mac still has.
    pub(super) fn restored_sync(&self, sync: ThreadTabsSync) -> ThreadTabsSync {
        sync.restored(&self.local_tabs())
    }

    /// Records where the pages this Mac moved are now, in every thread. A page someone used here for
    /// the first time is also this Mac's to host for agents from now on.
    pub(super) fn note_pages(&mut self, cx: &mut Context<'_, Self>) {
        let panel = self.right_panel.read(cx);
        let mut newly_used = false;
        let tabs = self.thread_panels.all_tabs(&self.right_panel_tabs);
        for (owner, surface, id) in tabs {
            let place = match &surface {
                PanelSurface::Browser(browser) => {
                    let note = panel.page_note(*browser, cx);
                    self.tab_sync.note(&owner, &id, *browser, note)
                }
                PanelSurface::Kind(RightPanelTab::Addon(addon)) => panel
                    .own_route(&owner, addon, cx)
                    .map(|route| (Destination::route(&route), None)),
                _ => None,
            };
            let used = panel.page_is_used(&owner, &surface, cx);
            let tabs = self
                .thread_panels
                .tabs_mut(&owner, &mut self.right_panel_tabs);
            let Some(tabs) = tabs else {
                continue;
            };
            if used && tabs.arrived(&id) {
                tabs.mark_used(&id);
                newly_used = true;
            }
            if surface == PanelSurface::Kind(RightPanelTab::Terminal)
                && !tabs.arrived(&id)
                && tabs.destination(&id).is_none()
            {
                tabs.navigate(&id, Destination::terminal(DEFAULT_TERMINAL_ID));
            }
            if let Some((destination, title)) = place {
                tabs.navigate(&id, destination);
                if let Some(title) = title {
                    tabs.rename(&id, &title);
                }
            }
        }
        if newly_used {
            self.sync_preview_host(cx);
        }
    }

    /// The Pull requests tab of thread `owner` went to `shown` here, or to its inbox. An agent that
    /// opens a pull request in a thread without that tab opens it, as in the thread that shows.
    pub(super) fn note_pull_request(
        &mut self,
        owner: &PanelOwner,
        shown: Option<Destination>,
        cx: &mut Context<'_, Self>,
    ) {
        let surface = PanelSurface::Kind(RightPanelTab::PullRequests);
        let is_shown = self.thread_panels.owner() == Some(owner);
        let tabs = self.thread_panels.tabs(owner, &self.right_panel_tabs);
        if !is_shown && shown.is_some() && tabs.is_none_or(|tabs| tabs.id_of(&surface).is_none()) {
            self.thread_panels.prepare(
                owner,
                RightPanelTab::PullRequests,
                &mut self.right_panel_tabs,
            );
        }
        self.right_panel
            .update(cx, |panel, _| panel.forget_waiting(owner, &surface));
        let tabs = self
            .thread_panels
            .tabs_mut(owner, &mut self.right_panel_tabs);
        if let Some(tabs) = tabs
            && let Some(id) = tabs.id_of(&surface).cloned()
        {
            tabs.navigate(&id, shown);
            self.save_thread_panels(cx);
        }
    }

    /// Whether another Mac named browser tab `id` of thread `owner` last.
    pub(super) fn retitled(&self, owner: &PanelOwner, id: &TabId) -> bool {
        let tab = (owner.clone(), id.clone());
        self.tab_sync.retitled.contains(&tab)
    }

    /// Records where the shown thread's `surface` went, for a surface that has no page to ask.
    pub(super) fn note_destination(
        &mut self,
        surface: &PanelSurface,
        destination: Option<Destination>,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(id) = self.right_panel_tabs.id_of(surface).cloned() else {
            return;
        };
        if self.right_panel_tabs.destination(&id) != destination.as_ref()
            && self.right_panel_tabs.navigate(&id, destination)
        {
            self.save_thread_panels(cx);
        }
    }

    /// Whether agents drive the page of `surface` in thread `owner` here: not one that nobody used
    /// here yet, which another Mac has, nor one that is closed everywhere else.
    pub(super) fn hosts_tab(&self, owner: &PanelOwner, surface: &PanelSurface) -> bool {
        self.thread_panels
            .tabs(owner, &self.right_panel_tabs)
            .is_some_and(|tabs| {
                tabs.id_of(surface)
                    .is_some_and(|id| !tabs.arrived(id) && !tabs.kept(id))
            })
    }

    /// What showing the shown thread's terminal may do.
    pub(super) fn terminal_start(&self) -> TerminalStart {
        let tabs = &self.right_panel_tabs;
        if let Some(request) = tabs.terminal_asked() {
            return TerminalStart::Asked(request);
        }
        let terminal = PanelSurface::Kind(RightPanelTab::Terminal);
        let Some(id) = tabs.id_of(&terminal) else {
            // The drawer a restart left open.
            return TerminalStart::Join;
        };
        match tabs.destination(id) {
            // One of ours that was not shared yet: it is the only terminal this app opens.
            None if !tabs.arrived(id) => TerminalStart::Join,
            Some(Destination::Terminal { terminal_id })
                if terminal_id.as_str() == DEFAULT_TERMINAL_ID =>
            {
                TerminalStart::Join
            }
            _ => TerminalStart::Never,
        }
    }

    /// Shares the tabs a moment from now.
    pub(super) fn share_tabs_soon(&mut self, cx: &mut Context<'_, Self>) {
        self.share_tabs_in(SHARE_DELAY, cx);
    }

    /// A page's title changed, and maybe nothing else.
    pub(super) fn share_title_soon(&mut self, cx: &mut Context<'_, Self>) {
        self.share_tabs_in(TITLE_SHARE_DELAY, cx);
    }

    /// Shares the tabs after `delay`. A share that is due sooner stands, so pages that keep
    /// changing cannot put it off.
    fn share_tabs_in(&mut self, delay: Duration, cx: &mut Context<'_, Self>) {
        let due = self.tab_sync.scheduled.as_ref();
        if self.tab_sync.latest.is_none() || due.is_some_and(|(due, _)| *due <= delay) {
            return;
        }
        let task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let _ = this.update(cx, |app, cx| app.share_tabs(cx));
        });
        self.tab_sync.scheduled = Some((delay, task));
    }

    /// Shares what changed here, when the profile does not have it yet.
    fn share_tabs(&mut self, cx: &mut Context<'_, Self>) {
        self.tab_sync.scheduled = None;
        if self.tab_sync.pushing {
            self.tab_sync.changed = true;
            return;
        }
        let profile = self.tab_sync.profile;
        let (Some(profile), Some(latest)) = (profile, self.tab_sync.latest.clone()) else {
            return;
        };
        // A Hub without sections cannot take one. The changes stay with the saved tabs.
        if !may_sync()
            || self.orbit.active_profile_id() != Some(profile)
            || latest.sections.is_none()
        {
            return;
        }
        self.note_pages(cx);
        let local = self.local_tabs();
        let sync = self.tab_sync.sync.clone();
        match sync.merge(&local, &latest) {
            Ok(merge) if merge.needs_push() => {}
            Ok(_) => return,
            Err(error) => {
                log::warn!("thread tabs not shared: {:?}", error.reason());
                return;
            }
        }
        #[cfg(test)]
        let client = self.tab_sync.client.clone();
        #[cfg(not(test))]
        let client: Option<OrbitProfileClient> = None;
        if client.is_none() && !crate::orbit_sync::orbit_sync_enabled_by_env() {
            return;
        }
        self.tab_sync.pushing = true;
        // Saved while the push runs: its answer may be lost, and this app may not see it.
        self.tab_sync.sync = sync.sending(&local, &latest);
        self.save_adopted_panels(cx);
        let sync = self.tab_sync.sync.clone();
        let scripted = client.is_some();
        let push = async move {
            let client = match client {
                Some(client) => client,
                None => OrbitProfileClient::live()
                    .map_err(|error| ProfileError::Unreachable(error.to_string()))?,
            };
            let (settings, merge) = client
                .push_thread_tabs(profile, &sync, &local, &latest)
                .await?;
            Ok((settings, merge, local))
        };
        cx.spawn(async move |this, cx| {
            // A Tokio task that ends after a `#[gpui::test]` trips the next one's scheduler.
            let outcome = if scripted {
                cx.background_executor().spawn(push).await
            } else {
                let pushed = crate::live::RT.spawn(push).await;
                pushed.unwrap_or_else(|error| Err(ProfileError::Unreachable(error.to_string())))
            };
            let _ = this.update(cx, |app, cx| app.finish_share(profile, outcome, cx));
        })
        .detach();
    }

    fn finish_share(
        &mut self,
        profile: i64,
        outcome: ProfileResult<(OrbitProfileSettings, ThreadTabsMerge, Vec<ThreadTabs>)>,
        cx: &mut Context<'_, Self>,
    ) {
        self.tab_sync.pushing = false;
        let mut retry = false;
        match outcome {
            // Those tabs went aside with what was being sent; their next merge finds out.
            _ if self.tab_sync.profile != Some(profile) => {}
            Ok((settings, merge, sent)) => {
                self.tab_sync.latest = Some(settings);
                self.adopt_merge(&sent, merge, cx);
            }
            Err(error) => {
                log::warn!("thread tabs not shared: {:?}", error.reason());
                retry = worth_retrying(&error);
            }
        }
        let changed = std::mem::take(&mut self.tab_sync.changed);
        if let Some(read) = self.tab_sync.waiting.take() {
            self.adopt_profile_tabs(read, cx);
        }
        if changed {
            self.share_tabs_soon(cx);
        } else if retry {
            self.share_tabs_in(SHARE_RETRY_DELAY, cx);
        }
    }

    /// The profile's settings were read: takes over what other Macs changed, and shares what
    /// changed here since.
    pub(super) fn adopt_profile_tabs(
        &mut self,
        read: OrbitProfileSettings,
        cx: &mut Context<'_, Self>,
    ) {
        if self.tab_sync.pushing || !may_sync() {
            self.tab_sync.wait(read);
            return;
        }
        if self.orbit.active_profile_id() != Some(read.profile_id) {
            // It waited while another profile was bound.
            return;
        }
        if self.show_profile(read.profile_id, cx) {
            // The read waited, and the profile's add-ons came before its pages were in place.
            self.reload_panel_addons(cx);
        }
        // A read can finish after a push that started later.
        let latest = self.tab_sync.latest.as_ref();
        if latest.is_some_and(|latest| latest.version > read.version) {
            return;
        }
        self.note_pages(cx);
        let local = self.local_tabs();
        match self.tab_sync.sync.merge(&local, &read) {
            Ok(merge) => {
                self.tab_sync.latest = Some(read);
                let changed = merge.needs_push();
                self.adopt_merge(&local, merge, cx);
                if changed {
                    self.share_tabs(cx);
                }
            }
            // A newer or malformed section is left alone, and nothing is written over it.
            Err(error) => {
                log::warn!("shared thread tabs not read: {:?}", error.reason());
                self.tab_sync.latest = None;
            }
        }
    }

    /// An update handover ended: applies the read that waited for it.
    pub(super) fn resume_tab_sync(&mut self, cx: &mut Context<'_, Self>) {
        if let Some(read) = self.tab_sync.waiting.take() {
            self.adopt_profile_tabs(read, cx);
        }
    }

    /// Takes over the merge of `sent` with the profile's tabs. What changed here since `sent` was
    /// read stays.
    fn adopt_merge(
        &mut self,
        sent: &[ThreadTabs],
        merge: ThreadTabsMerge,
        cx: &mut Context<'_, Self>,
    ) {
        let sent: HashMap<_, _> = sent.iter().map(|thread| (thread.key(), thread)).collect();
        let (mut changed, mut shown_changed) = (false, false);
        for thread in &merge.threads {
            let mine = sent.get(&thread.key()).copied();
            if mine.is_some_and(|mine| mine.tabs == thread.tabs && mine.selected == thread.selected)
                || !self.is_shared_thread(thread)
            {
                continue;
            }
            changed = true;
            shown_changed |= self.adopt_thread_tabs(mine, thread, cx);
        }
        if self.tab_sync.sync != merge.sync {
            self.tab_sync.sync = merge.sync;
            changed = true;
        }
        if !changed {
            return;
        }
        self.show_adopted_tabs(shown_changed, cx);
    }

    /// Shows, hosts and saves tabs that changed elsewhere, the shown thread's among them or not.
    fn show_adopted_tabs(&mut self, shown: bool, cx: &mut Context<'_, Self>) {
        if shown {
            self.layout.right_panel_tab = self.right_panel_surface().kind();
            self.sync_chat(cx);
            self.sync_browser_visibility(cx);
            self.sync_device_fleet(cx);
        } else {
            self.sync_preview_host(cx);
        }
        self.save_adopted_panels(cx);
        cx.notify();
    }

    /// Closes the Pull requests tab of thread `owner` when it is closed everywhere else and stayed only
    /// because its page may hold a comment. The page decides, on its document as it is then: nothing
    /// it reported before counts. Without its answer the tab stays.
    pub(super) fn close_kept_pull_request(
        &mut self,
        owner: &PanelOwner,
        cx: &mut Context<'_, Self>,
    ) {
        let surface = PanelSurface::Kind(RightPanelTab::PullRequests);
        let tabs = self.thread_panels.tabs(owner, &self.right_panel_tabs);
        if !tabs.is_some_and(|tabs| tabs.id_of(&surface).is_some_and(|id| tabs.kept(id))) {
            return;
        }
        let asked = self
            .right_panel
            .update(cx, |panel, cx| panel.ask_to_close(owner, cx));
        let Some((page, inputs, answer)) = asked else {
            return;
        };
        let (owner, profile) = (owner.clone(), self.tab_sync.profile);
        cx.spawn(async move |this, cx| {
            let Ok(Ok(answer)) = answer.await else {
                return;
            };
            let _ = this.update(cx, |app, cx| {
                if answer["followed"] != true || app.tab_sync.profile != profile {
                    return;
                }
                let panel = app.right_panel.read(cx);
                if panel.is_untouched(&owner, page, inputs, cx) {
                    app.release_kept_tab(&owner, &surface, cx);
                } else {
                    app.close_kept_pull_request(&owner, cx);
                }
            });
        })
        .detach();
    }

    fn release_kept_tab(
        &mut self,
        owner: &PanelOwner,
        surface: &PanelSurface,
        cx: &mut Context<'_, Self>,
    ) {
        let next = self
            .tab_sync
            .sync
            .selected(&owner.environment, &owner.thread);
        let shown = &mut self.right_panel_tabs;
        if !self.thread_panels.release(owner, surface, next, shown) {
            return;
        }
        let shown = self.thread_panels.owner() == Some(owner);
        self.close_adopted_tabs(owner, std::slice::from_ref(surface), cx);
        self.show_adopted_tabs(shown, cx);
    }

    /// Closes the pages of tabs that are gone from thread `owner`.
    fn close_adopted_tabs(
        &mut self,
        owner: &PanelOwner,
        closed: &[PanelSurface],
        cx: &mut Context<'_, Self>,
    ) {
        let shown = self.thread_panels.owner() == Some(owner);
        let shown_tabs = shown.then(|| self.right_panel_tabs.clone());
        self.right_panel.update(cx, |panel, cx| {
            if let Some(tabs) = shown_tabs {
                panel.set_tabs(tabs);
            }
            for surface in closed {
                panel.close_followed(owner, surface, cx);
            }
        });
        if shown && !closed.is_empty() && self.right_panel_tabs.tabs().is_empty() {
            self.right_panel_add_menu_open = false;
            self.layout.right_panel_open = false;
        }
    }

    /// Takes over one thread's tabs, shown or not. Whether they are the shown ones.
    fn adopt_thread_tabs(
        &mut self,
        mine: Option<&ThreadTabs>,
        thread: &ThreadTabs,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        let owner = PanelOwner::new(thread.environment_id.as_str(), thread.thread_id.as_str());
        let shown = self.thread_panels.owner() == Some(&owner);
        // A comment may wait in a page that an earlier Conn left and that is not mounted yet.
        let left = crate::panels::pull_request_page_key(&owner, self.tab_sync.page_scope());
        let left = conn_panel_browser::panel_session::PanelSessions::recorded(&left, cx).is_some();
        let panel = self.right_panel.clone();
        let adopted = {
            let panel = panel.read(cx);
            self.thread_panels
                .adopt(mine, thread, &mut self.right_panel_tabs, |surface| {
                    (left && *surface == PanelSurface::Kind(RightPanelTab::PullRequests))
                        || panel.has_unsaved_work(&owner, surface, cx)
                })
        };
        let tabs = self.thread_panels.tabs(&owner, &self.right_panel_tabs);
        let left: Vec<(PanelSurface, Option<Destination>)> = tabs
            .into_iter()
            .flat_map(|tabs| {
                let moved = adopted.navigated.iter();
                moved.filter_map(|id| {
                    Some((tabs.surface(id)?.clone(), tabs.destination(id).cloned()))
                })
            })
            .collect();
        let retitled = adopted
            .retitled
            .iter()
            .map(|id| (owner.clone(), id.clone()));
        self.tab_sync.retitled.extend(retitled);
        self.close_adopted_tabs(&owner, &adopted.closed, cx);
        panel.update(cx, |panel, cx| {
            for (surface, destination) in &left {
                panel.follow(&owner, surface, destination.as_ref(), cx);
            }
        });
        self.close_kept_pull_request(&owner, cx);
        shown
    }

    /// Hands every tab without an address of its own the place it was left at, after a restore. The
    /// Pull requests tab is at its inbox when it names no place, and a page that an earlier Conn left
    /// may still show a pull request.
    pub(super) fn follow_restored_tabs(&mut self, cx: &mut Context<'_, Self>) {
        let panels = &self.thread_panels;
        let shown = &self.right_panel_tabs;
        let inbox = PanelSurface::Kind(RightPanelTab::PullRequests);
        let left: Vec<(PanelOwner, PanelSurface, Option<Destination>)> = panels
            .all_tabs(shown)
            .into_iter()
            .filter(|(_, surface, _)| surface.kind() != RightPanelTab::Browser)
            .filter_map(|(owner, surface, id)| {
                let destination = panels.destination(&owner, &id, shown).cloned();
                (destination.is_some() || surface == inbox).then_some((owner, surface, destination))
            })
            .collect();
        self.right_panel.update(cx, |panel, cx| {
            for (owner, surface, destination) in &left {
                panel.follow(owner, surface, destination.as_ref(), cx);
            }
        });
    }

    /// Puts profile `profile`'s tabs and their pages in place. The first profile takes the tabs this
    /// Mac has. Whether another profile's were in place.
    pub(super) fn show_profile(&mut self, profile: i64, cx: &mut Context<'_, Self>) -> bool {
        if !may_sync() || self.tab_sync.profile == Some(profile) {
            return false;
        }
        self.note_pages(cx);
        let Some(old) = self.tab_sync.profile.replace(profile) else {
            self.tab_sync.first_profile = Some(profile);
            return false;
        };
        // The tabs of an empty workspace belong to no thread, so to no profile: they stay.
        let owned = self.thread_panels.owner().is_some();
        let mut shown = self.shown_thread_panel();
        self.thread_panels.switch(None, &mut shown);
        let mut next = self.tab_sync.others.remove(&profile).unwrap_or_default();
        next.panels.number_browsers_after(&self.thread_panels);
        let left = ProfileTabs {
            panels: std::mem::replace(&mut self.thread_panels, next.panels),
            sync: std::mem::replace(&mut self.tab_sync.sync, next.sync),
        };
        self.tab_sync.others.insert(old, left);
        self.tab_sync.latest = None;
        self.tab_sync.scheduled = None;
        if owned {
            self.right_panel_tabs = RightPanelTabs::default();
            self.layout.right_panel_open = false;
        }
        let scope = self.tab_sync.page_scope();
        let known = self
            .right_panel
            .update(cx, |panel, cx| panel.show_profile(old, profile, scope, cx));
        if !known {
            // This profile's tabs come from the saved file, or are none.
            self.follow_restored_tabs(cx);
        }
        self.sync_chat(cx);
        self.sync_browser_visibility(cx);
        self.save_adopted_panels(cx);
        cx.notify();
        true
    }

    /// The update handover ended.
    #[cfg(test)]
    pub(crate) fn resume_tab_sync_for_test(&mut self, cx: &mut Context<'_, Self>) {
        self.resume_tab_sync(cx);
    }

    /// Shares through `client` instead of the live Hub.
    #[cfg(test)]
    pub(crate) fn set_tab_client_for_test(&mut self, client: OrbitProfileClient) {
        self.tab_sync.client = Some(client);
    }

    /// The tabs of thread `owner` as the profile holds or will hold them.
    #[cfg(test)]
    pub(crate) fn shared_tabs_for_test(&self, owner: &PanelOwner) -> Option<ThreadTabs> {
        self.local_tabs().into_iter().find(|shared| {
            shared.environment_id.as_str() == owner.environment
                && shared.thread_id.as_str() == owner.thread
        })
    }

    /// The titles the strip draws for the shown thread's browser tabs.
    #[cfg(test)]
    pub(crate) fn strip_titles_for_test(&self, cx: &gpui_kit::App) -> Vec<String> {
        let titles = self.browser_tab_titles(cx).into_iter();
        titles.map(|(_, title)| title).collect()
    }

    /// The tabs of thread `owner`, shown or parked.
    #[cfg(test)]
    pub(crate) fn tabs_of_for_test(&self, owner: &PanelOwner) -> Option<&RightPanelTabs> {
        self.thread_panels.tabs(owner, &self.right_panel_tabs)
    }
}
