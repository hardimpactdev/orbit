//! The right panel's part in an update handover's live pages ([`crate::handover::cutover`]).
//!
//! The outgoing app lists the pages it hands over: every live Browser tab and web panel, with
//! the one on screen marked visible. The new copy paints the visible page's Observer frames in
//! place of the web surface it does not mount yet, and queues keys typed into it until it wins
//! the handover. Without a rendered Observer frame the handed-over PNG stands in.

use std::sync::Arc;

use conn_panel_browser::handover_queue;
use gpui_kit::TestSupportExt as _;
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Context, ImageSource, KeyDownEvent, KeyUpEvent, ObjectFit, RenderImage, div,
    img,
};

use super::{MaskIdentity, RightPanel, declarative_browser};
use crate::handover::cutover::{HandoverPageBinding, PageOwner};

/// The visible page's Observer frame (new copy).
pub(crate) struct ObserverFrame {
    page: u64,
    image: Arc<RenderImage>,
    /// What it stands in for, from the first render that shows a web surface.
    shows: Option<MaskIdentity>,
    /// A rendered frame was installed and drawn in the surface's place.
    painted: bool,
}

impl RightPanel {
    /// Every page this panel controls, with its binding (the one on screen is visible and
    /// focused) and a handle on its commands (outgoing app).
    pub(crate) fn handover_pages(
        &self,
        cx: &App,
    ) -> Vec<(HandoverPageBinding, conn_web::proxy::PageClient)> {
        let shown_page = self.shown_page(cx);
        let mut pages = Vec::new();
        let mut push = |owner: PageOwner,
                        live: Option<(
            conn_panel_browser::handover_observer::PageId,
            conn_web::proxy::PageClient,
        )>| {
            if let Some((page, client)) = live {
                let visible = shown_page == Some(page.0);
                pages.push((
                    HandoverPageBinding {
                        owner,
                        page: page.0,
                        focused: visible,
                        visible,
                    },
                    client,
                ));
            }
        };
        let browsers = if declarative_browser::is_enabled() {
            self.declarative_browser
                .as_ref()
                .map(|panel| panel.read(cx).tab_browsers())
                .unwrap_or_default()
        } else {
            self.browsers.clone()
        };
        for (tab, browser) in browsers {
            push(
                PageOwner::BrowserTab { tab },
                browser.read(cx).handover_page(),
            );
        }
        let mut hosts: Vec<_> = self.addon_hosts.values().collect();
        hosts.sort_by_key(|host| host.read(cx).owner_panel_key().to_owned());
        for host in hosts {
            let host = host.read(cx);
            push(
                PageOwner::Panel {
                    owner_panel_key: host.owner_panel_key().to_owned(),
                },
                host.handover_page(cx),
            );
        }
        pages
    }

    /// The page of the web surface on screen.
    fn shown_page(&self, cx: &App) -> Option<u64> {
        if !self.surface_visible {
            return None;
        }
        if self.tab == conn_state::RightPanelTab::Browser {
            let browser = self.shown_browser_panel(cx)?;
            return browser.read(cx).handover_page().map(|(page, _)| page.0);
        }
        let host = self.addon_hosts.get(self.shown_addon_id()?)?;
        host.read(cx).handover_page(cx).map(|(page, _)| page.0)
    }

    /// Paints `image`, a rendered Observer frame of `page`, in place of the web surface on
    /// screen until this copy may mount its own.
    pub(crate) fn set_observer_frame(
        &mut self,
        page: u64,
        image: Arc<RenderImage>,
        cx: &mut Context<'_, Self>,
    ) {
        let shows = self
            .observer_frame
            .as_mut()
            .and_then(|frame| frame.shows.take());
        let previous = self.observer_frame.replace(ObserverFrame {
            page,
            image,
            shows,
            painted: true,
        });
        if let Some(previous) = previous {
            cx.defer(move |cx| cx.drop_image(previous.image, None));
        }
        cx.notify();
    }

    /// Whether a rendered Observer frame was painted in the surface's place.
    pub(crate) fn observer_painted(&self) -> bool {
        self.observer_frame
            .as_ref()
            .is_some_and(|frame| frame.painted)
    }

    /// Drops the Observer frame (the PNG, if any, stands in again).
    pub(crate) fn clear_observer_frame(&mut self, cx: &mut Context<'_, Self>) {
        if let Some(frame) = self.observer_frame.take() {
            cx.defer(move |cx| cx.drop_image(frame.image, None));
            cx.notify();
        }
    }

    /// The Observer surface's focus, while it paints: focused, keys typed before this copy
    /// wins are queued for its page.
    pub(crate) fn observer_focus(&self) -> Option<gpui_kit::FocusHandle> {
        self.observer_frame
            .as_ref()
            .map(|_| self.observer_focus.clone())
    }

    /// The Observer frame for the surface on screen, bound to the first one it shows.
    pub(super) fn observed_web_surface(&mut self, identity: &MaskIdentity) -> Option<AnyElement> {
        let frame = self.observer_frame.as_mut()?;
        let bound = frame.shows.get_or_insert_with(|| identity.clone());
        if bound != identity {
            return None;
        }
        let page = frame.page;
        let image = frame.image.clone();
        Some(
            div()
                .id("right-panel-handover-observer")
                .test_support()
                .track_focus(&self.observer_focus)
                .size_full()
                .on_key_down(move |event: &KeyDownEvent, _window, cx| {
                    if handover_queue::capture_keystroke(
                        conn_panel_browser::handover_observer::PageId(page),
                        &event.keystroke,
                        true,
                    ) {
                        cx.stop_propagation();
                    }
                })
                .on_key_up(move |event: &KeyUpEvent, _window, cx| {
                    if handover_queue::capture_keystroke(
                        conn_panel_browser::handover_observer::PageId(page),
                        &event.keystroke,
                        false,
                    ) {
                        cx.stop_propagation();
                    }
                })
                .child(
                    img(ImageSource::Render(image))
                        .size_full()
                        .object_fit(ObjectFit::Fill),
                )
                .into_any_element(),
        )
    }
}

/// A rendered Observer frame as an image GPUI draws (GPUI keeps BGRA in its RGBA buffer).
pub(crate) fn observer_image(frame: conn_web::FrameSnapshot) -> Option<Arc<RenderImage>> {
    if !conn_panel_browser::handover_observer::rendered(&frame) {
        return None;
    }
    let buffer = image::RgbaImage::from_raw(frame.width, frame.height, frame.bgra)?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(buffer)])))
}
