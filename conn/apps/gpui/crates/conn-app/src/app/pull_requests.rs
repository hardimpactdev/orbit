//! Opens pull requests in Mission Control. Threads, thread details, Linked items, agent tools, Back
//! from a pull request's code and Retry all come through [`ConnMacApp::open_pull_request`].
//!
//! - It asks the page of the thread and profile it was asked in, also once another one shows.
//! - It only counts as open once the page proves that exactly this pull request shows. Anything else
//!   is a failure: the caller gets it, and the thread's panel says so above a page that stays as it
//!   was. Nothing falls back to the list of pull requests or to a browser.
//! - A later request in the same thread replaces it.

use conn_state::{PanelOwner, PanelSurface, RightPanelTab};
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
        let tools = page.as_ref().map(|page| {
            page.update(cx, |page, cx| {
                page.make_page_for_agent(cx);
                page.wait_for_tools(PAGE_LOAD_WAIT_TIMEOUT, cx)
            })
        });
        let tools = tools.map_err(Clone::clone);
        let page = page.map(|page| page.downgrade());
        let scope = self.tab_sync.page_scope();
        cx.spawn(async move |this, cx| {
            let latest = |cx: &mut gpui_kit::AsyncApp| {
                this.read_with(cx, |app, cx| {
                    app.right_panel.read(cx).is_latest_pull_request(&ticket)
                })
                .unwrap_or_default()
            };
            let outcome: Opened = async {
                // A page that reports no tools in time still gets the call: it answers for itself.
                let offered = tools?.await.ok().flatten();
                if !latest(cx) {
                    return Err(call.failed(PullRequestError::Superseded));
                }
                if offered.is_some_and(|tools| !call.offered_by(&tools)) {
                    return Err(call.failed(PullRequestError::Failed).because(
                        "This Mission Control cannot open pull requests yet. Update the Orbit panel.",
                    ));
                }
                let args = call.args.clone();
                let answer = page?.update(cx, |page, cx| {
                    let any = ToolCallContextScope::Any;
                    page.invoke_tool_with(call.tool, args, TOOL_CALL_TIMEOUT, any, cx)
                });
                let gone = || call.failed(PullRequestError::Superseded);
                let answer = answer.map_err(|_| gone())?.await.map_err(|_| gone())?;
                if !latest(cx) {
                    return Err(gone());
                }
                match answer {
                    Ok(answer) => call.proven_by(&answer),
                    Err(error) => Err(call.failed(PullRequestError::of_call(&error))),
                }
            }
            .await;
            if let Err(failure) = &outcome {
                log::warn!("did not open {}: {}", call.target, failure.error.code());
            }
            let _ = this.update(cx, |app, cx| {
                let failure = outcome.as_ref().err().cloned();
                app.right_panel.update(cx, |panel, cx| {
                    panel.finish_pull_request(&ticket, failure, cx);
                });
                // Another profile's tabs are not the ones it opened in.
                if outcome.is_ok() && app.tab_sync.page_scope() == scope {
                    app.keep_mission_control_tab(owner.as_ref(), cx);
                }
            });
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

    /// The pull request shows in thread `owner`'s page: its tab is open there, as in the thread on
    /// screen, and is saved with where the page went.
    fn keep_mission_control_tab(&mut self, owner: Option<&PanelOwner>, cx: &mut Context<'_, Self>) {
        let tab = RightPanelTab::Addon(MISSION_CONTROL_ADDON_ID.to_owned());
        if let Some(owner) = owner
            && self.thread_panels.owner() != Some(owner)
        {
            let tabs = self.thread_panels.tabs(owner, &self.right_panel_tabs);
            let surface = PanelSurface::Kind(tab.clone());
            if tabs.is_none_or(|tabs| tabs.id_of(&surface).is_none()) {
                self.thread_panels
                    .prepare(owner, tab, &mut self.right_panel_tabs);
            }
            self.right_panel.update(cx, |panel, cx| {
                panel.keep_page(owner, MISSION_CONTROL_ADDON_ID, cx);
            });
            self.sync_preview_host(cx);
        }
        self.save_thread_panels(cx);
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
