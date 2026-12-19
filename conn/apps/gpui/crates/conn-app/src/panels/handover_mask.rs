//! A web surface's place during an update handover ([`crate::handover`]).
//!
//! The outgoing app hands over the last frame of the Browser tab or web panel on screen. The new
//! copy mounts no Chromium surface while the old process still holds the browser profile, and
//! shows that frame in its place. Once Chromium may start, the live surface mounts under the
//! frame, which stays until the page draws (or fails), the tab changes, or
//! [`crate::handover::MASK_TIMEOUT`] passes.

use std::sync::Arc;

use conn_state::{PanelSurface, RightPanelTab};
use gpui_kit::TestSupportExt as _;
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, Context, ImageSource, ObjectFit, RenderImage, div, img};

use super::{RightPanel, addons, declarative_browser};

/// The outgoing app's last frame of the surface this panel shows first.
pub(crate) struct HandoverMask {
    image: Arc<RenderImage>,
    /// The surface it stands in for, from the first render that shows a web surface.
    surface: Option<PanelSurface>,
}

impl RightPanel {
    /// The frame of the Browser tab or web panel on screen, for the new copy of a handover.
    pub(crate) fn shown_web_frame(&self, cx: &App) -> Option<Arc<RenderImage>> {
        if !self.surface_visible {
            return None;
        }
        if self.tab == RightPanelTab::Browser {
            if declarative_browser::is_enabled() {
                return None;
            }
            return self.active_browser_entity()?.read(cx).drawn_frame();
        }
        let host = self.addon_hosts.get(self.shown_addon_id()?)?;
        host.read(cx).drawn_frame(cx)
    }

    /// Shows `image` in place of the first web surface until its page draws.
    pub(crate) fn set_handover_mask(
        &mut self,
        image: Arc<RenderImage>,
        cx: &mut Context<'_, Self>,
    ) {
        self.handover_mask = Some(HandoverMask {
            image,
            surface: None,
        });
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
        let moved = mask
            .surface
            .as_ref()
            .is_none_or(|surface| *surface != self.surface());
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
        self.tab == RightPanelTab::Browser && !declarative_browser::is_enabled()
            || self.shown_addon_id().is_some()
    }

    /// Whether the shown web surface drew a frame, or shows why it did not.
    fn web_surface_settled(&self, cx: &App) -> bool {
        if self.tab == RightPanelTab::Browser {
            return self.active_browser_entity().is_none_or(|browser| {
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
        if !crate::handover::cef_deferred() || !self.shows_web_surface() {
            return None;
        }
        let surface = self.surface();
        let image = self.handover_mask.as_mut().and_then(|mask| {
            let bound = mask.surface.get_or_insert_with(|| surface.clone());
            (*bound == surface).then(|| mask.image.clone())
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
        if !self.shows_web_surface() || mask.surface.as_ref() != Some(&self.surface()) {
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

    #[cfg(test)]
    pub(crate) fn handover_mask_held_for_test(&self) -> bool {
        self.handover_mask.is_some()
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
