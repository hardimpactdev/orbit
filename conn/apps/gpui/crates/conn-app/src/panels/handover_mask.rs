//! A web surface's place during an update handover ([`crate::handover`]).
//!
//! The outgoing app hands over the last frame of the Browser tab or web panel on screen. The new
//! copy mounts no Chromium surface while the old process still holds the browser profile, and
//! shows that frame in its place. Once Chromium may start, the live surface mounts under the
//! frame, which stays until the page draws (or fails), the thread or tab changes, or
//! [`crate::handover::MASK_TIMEOUT`] passes. Legacy and declarative Browser tabs both count.

use std::sync::Arc;

use conn_state::{PanelOwner, PanelSurface, RightPanelTab};
use gpui_kit::TestSupportExt as _;
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, Context, Entity, ImageSource, ObjectFit, RenderImage, div, img};

use super::browser::BrowserPanel;
use super::{RightPanel, addons, declarative_browser};

/// Which thread's which surface a handed-over frame shows.
pub(crate) type MaskIdentity = (Option<PanelOwner>, PanelSurface);

/// The outgoing app's last frame of the surface this panel shows first.
pub(crate) struct HandoverMask {
    image: Arc<RenderImage>,
    /// What it stands in for, from the first render that shows a web surface.
    shows: Option<MaskIdentity>,
}

impl RightPanel {
    /// The frame of the Browser tab or web panel on screen, for the new copy of a handover.
    pub(crate) fn shown_web_frame(&self, cx: &App) -> Option<Arc<RenderImage>> {
        if !self.surface_visible {
            return None;
        }
        if self.tab == RightPanelTab::Browser {
            return self.shown_browser_panel(cx)?.read(cx).drawn_frame();
        }
        let host = self.addon_hosts.get(self.shown_addon_id()?)?;
        host.read(cx).drawn_frame(cx)
    }

    /// The thread and web surface on screen, if a web surface shows.
    pub(crate) fn shown_web_identity(&self) -> Option<MaskIdentity> {
        (self.surface_visible && self.shows_web_surface())
            .then(|| (self.owner.clone(), self.surface()))
    }

    /// The Browser tab's browser on screen, legacy or declarative.
    fn shown_browser_panel(&self, cx: &App) -> Option<Entity<BrowserPanel>> {
        if declarative_browser::is_enabled() {
            return self.declarative_browser.as_ref()?.read(cx).active_browser();
        }
        self.active_browser_entity()
    }

    /// Drops the handed-over frame.
    pub(crate) fn clear_handover_mask(&mut self, cx: &mut Context<'_, Self>) {
        if self.handover_mask.take().is_some() {
            cx.notify();
        }
    }

    /// Whether a handed-over frame still waits for its page.
    pub(crate) fn handover_mask_held(&self) -> bool {
        self.handover_mask.is_some()
    }

    /// Shows `image` in place of the first web surface until its page draws.
    pub(crate) fn set_handover_mask(
        &mut self,
        image: Arc<RenderImage>,
        cx: &mut Context<'_, Self>,
    ) {
        self.handover_mask = Some(HandoverMask { image, shows: None });
        cx.notify();
    }

    /// Lets the mask go once its surface drew, failed or is no longer shown, or when
    /// `timed_out`. Returns whether it stays.
    pub(crate) fn settle_handover_mask(
        &mut self,
        timed_out: bool,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        let Some(mask) = &self.handover_mask else {
            return false;
        };
        let moved = mask.shows.as_ref() != Some(&self.identity());
        if timed_out || moved || !self.shows_web_surface() || self.web_surface_settled(cx) {
            self.handover_mask = None;
            cx.notify();
            return false;
        }
        true
    }

    /// The web panel add-on the active tab shows, if any.
    fn shown_addon_id(&self) -> Option<&str> {
        match &self.tab {
            RightPanelTab::Api => Some(addons::API_CLIENT_ADDON_ID),
            RightPanelTab::Mcp => Some(addons::MCP_ADDON_ID),
            RightPanelTab::LinkedItems => Some(addons::LINKED_ITEMS_ADDON_ID),
            RightPanelTab::Tasks if self.task_agent_overlay.is_none() => {
                Some(addons::TASKS_ADDON_ID)
            }
            RightPanelTab::PullRequests => Some(addons::PULL_REQUEST_ADDON_ID),
            RightPanelTab::Addon(id)
                if !(id == addons::TASKS_ADDON_ID && self.task_agent_overlay.is_some()) =>
            {
                Some(id.as_str())
            }
            _ => None,
        }
    }

    /// Whether the active tab is a Chromium surface: a Browser tab or a web panel.
    fn shows_web_surface(&self) -> bool {
        self.tab == RightPanelTab::Browser || self.shown_addon_id().is_some()
    }

    fn identity(&self) -> MaskIdentity {
        (self.owner.clone(), self.surface())
    }

    /// Whether the shown web surface drew a frame, or shows why it did not.
    fn web_surface_settled(&self, cx: &App) -> bool {
        if self.tab == RightPanelTab::Browser {
            return self.shown_browser_panel(cx).is_none_or(|browser| {
                let browser = browser.read(cx);
                browser.drawn_frame().is_some() || browser.shows_load_error()
            });
        }
        let Some(host) = self
            .shown_addon_id()
            .and_then(|id| self.addon_hosts.get(id))
        else {
            return true;
        };
        let host = host.read(cx);
        host.drawn_frame(cx).is_some() || host.shows_failure(cx)
    }

    /// While Chromium waits for the old process, what stands in for the active web surface
    /// (which is not mounted): the handed-over frame, else an empty place.
    pub(super) fn deferred_web_surface(&mut self) -> Option<AnyElement> {
        if !crate::handover::outgoing_alive() || !self.shows_web_surface() {
            return None;
        }
        let identity = self.identity();
        let image = self.handover_mask.as_mut().and_then(|mask| {
            let bound = mask.shows.get_or_insert_with(|| identity.clone());
            (*bound == identity).then(|| mask.image.clone())
        });
        Some(match image {
            Some(image) => mask_element(image),
            None => div().size_full().into_any_element(),
        })
    }

    /// Lays the handed-over frame over the live web surface `body` until it draws.
    pub(super) fn cover_with_handover_mask(&self, body: AnyElement) -> AnyElement {
        let Some(mask) = &self.handover_mask else {
            return body;
        };
        if !self.shows_web_surface() || mask.shows.as_ref() != Some(&self.identity()) {
            return body;
        }
        div()
            .relative()
            .size_full()
            .child(body)
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .child(mask_element(mask.image.clone())),
            )
            .into_any_element()
    }
}

fn mask_element(image: Arc<RenderImage>) -> AnyElement {
    div()
        .id("right-panel-handover-mask")
        .test_support()
        .size_full()
        .child(
            img(ImageSource::Render(image))
                .size_full()
                .object_fit(ObjectFit::Fill),
        )
        .into_any_element()
}
