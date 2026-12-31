//! Opens pull requests in Mission Control. Threads, thread details, Linked items, agent tools, Back
//! from a pull request's code and Retry all come through [`ConnMacApp::open_pull_request`].
//!
//! - It asks the page of the thread and profile it was asked in, also once another one shows.
//! - It only counts as open once the page proves that exactly this pull request shows. Anything else
//!   is a failure: the caller gets it, and the thread's panel says so above a page that stays as it
//!   was. Nothing falls back to the list of pull requests or to a browser.
//! - A later request in the same thread replaces it. Only the latest is ever sent: each waits for the
//!   page here, never in the page's queue, where it could not be taken back.
//! - An open pull request has a tab in the thread and profile that asked, whatever shows by then.

use conn_state::thread_tabs::Destination;
use conn_state::{PanelOwner, PanelSurface, RightPanelTab, RightPanelTabs};
use gpui_kit::{Context, Entity, Window};
use serde_json::Value;
use tokio::sync::oneshot;

use super::ConnMacApp;
use crate::panels::MISSION_CONTROL_MISSING;
use crate::panels::addons::MISSION_CONTROL_ADDON_ID;
use crate::panels::pull_request_open::{
    PullRequestCall, PullRequestError, PullRequestFailure, PullRequestTarget,
};
use crate::panels::web_panel::{
    HostActionAnswer, HostActionFailure, PAGE_LOAD_WAIT_TIMEOUT, TOOL_CALL_TIMEOUT,
    ToolCallContextScope, WebPanelHost,
};

/// How long a page that is not there yet may take to load.
const LOAD_WAIT: std::time::Duration = PAGE_LOAD_WAIT_TIMEOUT.saturating_mul(2);

/// What Mission Control showed, or why the pull request is not there.
type Opened = Result<Value, PullRequestFailure>;

impl ConnMacApp {
    /// Opens a linked pull request in the thread that shows. A failure shows in its panel.
    pub(crate) fn open_pull_request_link(
        &mut self,
        host: Option<&str>,
        repository: &str,
        number: i64,
        url: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let owner = self.thread_panels.owner().cloned();
        match PullRequestTarget::from_link(host, repository, number, url) {
            Ok(target) => {
                let call = PullRequestCall::new(target);
                drop(self.open_pull_request(owner, call, window, cx));
            }
            Err(failure) => self.refuse_pull_request(failure, cx),
        }
    }

    /// Mission Control's tab of the thread that shows, with `failure` above its page.
    fn refuse_pull_request(&mut self, failure: PullRequestFailure, cx: &mut Context<'_, Self>) {
        log::warn!("no pull request to open: {}", failure.error.code());
        let tab = RightPanelTab::Addon(MISSION_CONTROL_ADDON_ID.to_owned());
        self.select_right_panel_tab(tab, cx);
        self.right_panel
            .update(cx, |panel, cx| panel.refuse_pull_request(failure, cx));
    }

    /// A page asked for `call`, and hears how it ended.
    pub(super) fn answer_pull_request(
        &mut self,
        owner: Option<PanelOwner>,
        call: Result<PullRequestCall, PullRequestFailure>,
        answer: Option<HostActionAnswer>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let failed = |failure: &PullRequestFailure| HostActionFailure {
            invalid: failure.error == PullRequestError::Invalid,
            message: failure.to_string(),
        };
        let opened = match call {
            Ok(call) => self.open_pull_request(owner, call, window, cx),
            Err(failure) => {
                if let Some(answer) = answer {
                    answer.send(Err(failed(&failure)));
                }
                if self.thread_panels.owner() == owner.as_ref() {
                    self.refuse_pull_request(failure, cx);
                }
                return;
            }
        };
        let Some(answer) = answer else {
            return;
        };
        cx.spawn(async move |_, _| {
            if let Ok(outcome) = opened.await {
                answer.send(outcome.map(drop).map_err(|failure| failed(&failure)));
            }
        })
        .detach();
    }

    /// Opens one pull request in Mission Control's page of thread `owner` (`None` for the page beside
    /// no thread). In the thread that shows, its tab opens at once; in another one, once the pull
    /// request is there. It never shows a thread or takes the keyboard.
    pub(crate) fn open_pull_request(
        &mut self,
        owner: Option<PanelOwner>,
        call: PullRequestCall,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> oneshot::Receiver<Opened> {
        let (tx, rx) = oneshot::channel();
        let shown = self.thread_panels.owner() == owner.as_ref();
        if shown {
            let tab = RightPanelTab::Addon(MISSION_CONTROL_ADDON_ID.to_owned());
            self.select_right_panel_tab(tab, cx);
        }
        let ticket = self.right_panel.update(cx, |panel, cx| {
            panel.begin_pull_request(owner.clone(), call.clone(), cx)
        });
        let page = self.mission_control_page(owner.as_ref(), shown, &call, window, cx);
        let waits = page.as_ref().map(|page| {
            page.update(cx, |page, cx| {
                page.make_page_for_agent(cx);
                if page.load_failure().is_some() {
                    // Nothing else would load it again. There is no document that could hold text.
                    page.reload(cx);
                }
                (
                    page.wait_for_tools(LOAD_WAIT, cx),
                    page.wait_for_load(LOAD_WAIT, cx),
                )
            })
        });
        let waits = waits.map_err(Clone::clone);
        let page = page.map(|page| page.downgrade());
        let profile = self.tab_sync.profile;
        cx.spawn(async move |this, cx| {
            let latest = |cx: &mut gpui_kit::AsyncApp| {
                this.read_with(cx, |app, cx| {
                    app.right_panel.read(cx).is_latest_pull_request(&ticket)
                })
                .unwrap_or_default()
            };
            let outcome: Opened = async {
                // A page that reports no tools in time still gets the call: it answers for itself.
                let (tools, loaded) = waits?;
                let offered = tools.await.ok().flatten();
                let _ = loaded.await;
                let page = page.as_ref().map_err(Clone::clone)?;
                if !latest(cx) {
                    return Err(call.failed(PullRequestError::Superseded));
                }
                if offered.is_some_and(|tools| !call.offered_by(&tools)) {
                    return Err(call.failed(PullRequestError::Failed).because(
                        "This Mission Control cannot open pull requests yet. Update the Orbit panel.",
                    ));
                }
                let args = call.args.clone();
                let answer = page.update(cx, |page, cx| {
                    let any = ToolCallContextScope::Any;
                    (!page.is_loading(cx))
                        .then(|| page.invoke_tool_with(call.tool, args, TOOL_CALL_TIMEOUT, any, cx))
                });
                let gone = || call.failed(PullRequestError::Superseded);
                let answer = answer
                    .map_err(|_| gone())?
                    .ok_or_else(|| call.failed(PullRequestError::Timeout))?;
                let answer = answer.await.map_err(|_| gone())?;
                if !latest(cx) {
                    return Err(gone());
                }
                match answer {
                    Ok(answer) => call.proven_by(&answer),
                    Err(error) => Err(call.failed(PullRequestError::of_call(&error))),
                }
            }
            .await;
            let outcome = this
                .update(cx, |app, cx| {
                    let outcome = outcome.and_then(|answer| {
                        let page = page.ok().and_then(|page| page.upgrade());
                        let kept = page.is_some_and(|page| {
                            app.keep_mission_control_tab(owner.as_ref(), profile, &page, cx)
                        });
                        let lost = || {
                            call.failed(PullRequestError::Failed)
                                .because("The thread that asked has no place for it any more.")
                        };
                        if kept { Ok(answer) } else { Err(lost()) }
                    });
                    let failure = outcome.as_ref().err().cloned();
                    app.right_panel.update(cx, |panel, cx| {
                        panel.finish_pull_request(&ticket, failure, cx);
                    });
                    outcome
                })
                .unwrap_or_else(|_| Err(call.failed(PullRequestError::Superseded)));
            if let Err(failure) = &outcome {
                log::warn!("did not open {}: {}", call.target, failure.error.code());
            }
            let _ = tx.send(outcome);
        })
        .detach();
        rx
    }

    /// Mission Control's page of thread `owner`, or why there is none to ask.
    fn mission_control_page(
        &mut self,
        owner: Option<&PanelOwner>,
        shown: bool,
        call: &PullRequestCall,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Result<Entity<WebPanelHost>, PullRequestFailure> {
        let failed = |why: String| call.failed(PullRequestError::Failed).because(why);
        if crate::handover::outgoing_alive() {
            return Err(failed("Conn is finishing an update. Try again.".to_owned()));
        }
        let addon = self
            .resolve_panel_addon(MISSION_CONTROL_ADDON_ID, None, cx)
            .ok_or_else(|| failed(MISSION_CONTROL_MISSING.to_owned()))?;
        if let Some(reason) = addon.unavailable_reason() {
            return Err(failed(reason));
        }
        let target = match owner {
            // Its page went with the empty workspace it belonged to.
            None if !shown => return Err(call.failed(PullRequestError::Superseded)),
            Some(owner) if !shown => {
                let target = self.owner_panel_target(owner, MISSION_CONTROL_ADDON_ID);
                Some((owner, target.map_err(failed)?))
            }
            _ => None,
        };
        let has_project = match &target {
            Some((_, target)) => target.has_project,
            None => self.shown_thread_has_project(),
        };
        if addon.manifest.needs_project && !has_project {
            return Err(failed(
                "This profile opens Mission Control only in a project thread.".to_owned(),
            ));
        }
        self.right_panel.update(cx, |panel, cx| match target {
            Some((owner, target)) => {
                let tab = RightPanelTab::Addon(MISSION_CONTROL_ADDON_ID.to_owned());
                panel
                    .ensure_owner_web_panel(owner, &tab, target.context, window, cx)
                    .map_err(failed)
            }
            None => panel
                .shown_mission_control(window, cx)
                .ok_or_else(|| failed(MISSION_CONTROL_MISSING.to_owned())),
        })
    }

    /// The pull request shows in `page`, thread `owner`'s in profile `profile`: its tab is open there
    /// too, and is saved with where the page went. In the thread on screen that is as if it had been
    /// there from the start. Whether there was a place for it.
    fn keep_mission_control_tab(
        &mut self,
        owner: Option<&PanelOwner>,
        profile: Option<i64>,
        page: &Entity<WebPanelHost>,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        let Some(owner) = owner else {
            // The tabs beside no thread are every profile's, and it opened there at the start.
            self.save_thread_panels(cx);
            return true;
        };
        let tab = RightPanelTab::Addon(MISSION_CONTROL_ADDON_ID.to_owned());
        let surface = PanelSurface::Kind(tab.clone());
        let is_open =
            |tabs: Option<&RightPanelTabs>| tabs.is_some_and(|tabs| tabs.id_of(&surface).is_some());
        // The first profile a Mac binds takes the tabs from before it.
        let profile = profile.or(self.tab_sync.first_profile);
        if profile == self.tab_sync.profile {
            if !is_open(self.thread_panels.tabs(owner, &self.right_panel_tabs)) {
                if self.thread_panels.owner() == Some(owner) {
                    self.select_right_panel_tab(tab, cx);
                } else {
                    self.thread_panels
                        .prepare(owner, tab, &mut self.right_panel_tabs);
                }
            }
            page.update(cx, |page, _| page.set_tab_open(true));
            self.sync_preview_host(cx);
            self.save_thread_panels(cx);
            return true;
        }
        let route = page.read(cx).own_route();
        let other = profile.and_then(|profile| self.tab_sync.others.get_mut(&profile));
        let Some(other) = other else {
            return false;
        };
        // None of that profile's threads shows.
        let shown = &mut RightPanelTabs::default();
        if !is_open(other.panels.tabs(owner, shown)) {
            other.panels.prepare(owner, tab, shown);
        }
        if let Some(tabs) = other.panels.tabs_mut(owner, shown)
            && let Some(id) = tabs.id_of(&surface).cloned()
            && let Some(route) = route.as_deref().and_then(Destination::route)
        {
            tabs.navigate(&id, Some(route));
        }
        page.update(cx, |page, _| page.set_tab_open(true));
        self.save_adopted_panels(cx);
        true
    }

    /// Shows the list of pull requests, for a page that asked for just that.
    pub(super) fn open_pull_requests_overview(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(owner) = self.thread_panels.owner().cloned() else {
            return;
        };
        let args = serde_json::json!({ "tab": "pull-requests" });
        let (id, tool) = (MISSION_CONTROL_ADDON_ID, "orbit_navigate");
        if let Err(error) = self.start_addon_tool_call(&owner, id, tool, args, window, cx) {
            log::warn!("did not show the pull requests: {error}");
        }
    }
}
