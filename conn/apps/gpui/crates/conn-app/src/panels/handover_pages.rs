//! The right panel's part in an update handover's live pages ([`crate::handover::cutover`]). That
//! of the panel windows is in [`super::window`].
//!
//! The outgoing app lists the pages it hands over: every live Browser tab and web panel, with
//! the one on screen marked visible. The new copy paints the visible page's Observer frames in
//! place of the web surface it does not mount yet, and queues keys typed into it until it wins
//! the handover. Without a rendered Observer frame (a host or CEF version that does not match,
//! so this copy starts its own browser) the place stays empty until its own page draws.

use std::sync::Arc;

use conn_panel_browser::handover_observer::{HandoverPage, PageId};
use conn_panel_browser::handover_queue;
use conn_state::{PanelOwner, PanelSurface, RightPanelTab};
use gpui_kit::TestSupportExt as _;
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Context, Entity, FocusHandle, ImageSource, KeyDownEvent, KeyUpEvent,
    Keystroke, ObjectFit, RenderImage, div, img,
};

use super::browser::BrowserPanel;
use super::{RightPanel, declarative_browser};
use crate::handover::cutover::{HandoverPageBinding, PageOwner};

/// Which thread's which surface an Observer frame shows.
pub(crate) type SurfaceIdentity = (Option<PanelOwner>, PanelSurface);

/// The visible page's Observer frame (new copy).
pub(crate) struct ObserverFrame {
    page: u64,
    image: Arc<RenderImage>,
    /// What it stands in for, from the first render that shows a web surface.
    shows: Option<SurfaceIdentity>,
    /// A rendered frame was installed and drawn in the surface's place.
    painted: bool,
}

impl RightPanel {
    /// The Browser tab's browser on screen, legacy or declarative.
    pub(super) fn shown_browser_panel(&self, cx: &App) -> Option<Entity<BrowserPanel>> {
        if declarative_browser::is_enabled() {
            return self.declarative_browser.as_ref()?.read(cx).active_browser();
        }
        self.active_browser_entity()
    }

    /// The web panel add-on the active tab shows, if any.
    pub(super) fn shown_addon_id(&self) -> Option<&str> {
        match &self.tab {
            RightPanelTab::Addon(id) if !self.page_covered_by_task_agent(id) => Some(id.as_str()),
            _ => None,
        }
    }

    /// Whether the active tab is a Chromium surface: a Browser tab or a web panel.
    fn shows_web_surface(&self) -> bool {
        self.tab == RightPanelTab::Browser || self.shown_addon_id().is_some()
    }

    fn identity(&self) -> SurfaceIdentity {
        (self.owner.clone(), self.surface())
    }

    /// While Chromium waits for the old process, what stands in for the active web surface
    /// (which is not mounted): the page's live Observer frame, else an empty place.
    pub(super) fn deferred_web_surface(&mut self) -> Option<AnyElement> {
        if !crate::handover::outgoing_alive() || !self.shows_web_surface() {
            return None;
        }
        let identity = self.identity();
        Some(
            self.observed_web_surface(&identity)
                .unwrap_or_else(|| div().size_full().into_any_element()),
        )
    }

    /// Every page this panel controls, with its binding (the one on screen is visible and
    /// focused) and a handle on its commands (outgoing app).
    pub(crate) fn handover_pages(&self, cx: &App) -> Vec<(HandoverPageBinding, HandoverPage)> {
        let shown_page = self.shown_page(cx);
        let mut pages = Vec::new();
        let mut push = |owner: PageOwner, live: Option<HandoverPage>, typed: bool| {
            if let Some(live) = live {
                let visible = shown_page == Some(live.page.0);
                pages.push((
                    HandoverPageBinding {
                        owner,
                        page: live.page.0,
                        focused: visible,
                        visible,
                        typed,
                    },
                    live,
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
                browser.read(cx).holds_text(),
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
                host.holds_text(cx),
            );
        }
        pages
    }

    /// The page of the web surface on screen.
    fn shown_page(&self, cx: &App) -> Option<u64> {
        if !self.surface_visible {
            return None;
        }
        if self.tab == RightPanelTab::Browser {
            let browser = self.shown_browser_panel(cx)?;
            return browser.read(cx).handover_page().map(|live| live.page.0);
        }
        let host = self.addon_hosts.get(self.shown_addon_id()?)?;
        host.read(cx).handover_page(cx).map(|live| live.page.0)
    }

    /// Paints `image`, a rendered Observer frame of `page`, in place of the web surface on
    /// screen until this copy may mount its own.
    pub(crate) fn set_observer_frame(
        &mut self,
        page: u64,
        image: Arc<RenderImage>,
        cx: &mut Context<'_, Self>,
    ) {
        // Another page than before shows on another surface.
        let shows = self
            .observer_frame
            .as_mut()
            .filter(|frame| frame.page == page)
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
    #[cfg(test)]
    pub(crate) fn observer_painted(&self) -> bool {
        self.observer_frame
            .as_ref()
            .is_some_and(|frame| frame.painted)
    }

    /// Whether a rendered Observer frame of `page` was painted in the surface's place.
    pub(crate) fn observer_paints(&self, page: u64) -> bool {
        self.observer_frame
            .as_ref()
            .is_some_and(|frame| frame.page == page && frame.painted)
    }

    /// Drops the Observer frame (an empty place stands in until the page mounts).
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
    fn observed_web_surface(&mut self, identity: &SurfaceIdentity) -> Option<AnyElement> {
        let frame = self.observer_frame.as_mut()?;
        let bound = frame.shows.get_or_insert_with(|| identity.clone());
        if bound != identity {
            return None;
        }
        Some(observed_page(
            "right-panel-handover-observer",
            &self.observer_focus,
            frame.page,
            Some(frame.image.clone()),
            None,
        ))
    }
}

/// Takes a key typed into a page's stand-in that is not kept for the page any more.
pub(super) type SendKey = std::rc::Rc<dyn Fn(&Keystroke, bool, &App)>;

/// What stands in for the web surface of `page` until this copy mounts it: `image`, its newest
/// Observer frame, or an empty place. Keys typed into it are kept for the page until its surface
/// took them, and go to `send` from then on.
pub(super) fn observed_page(
    id: &'static str,
    focus: &FocusHandle,
    page: u64,
    image: Option<Arc<RenderImage>>,
    send: Option<SendKey>,
) -> AnyElement {
    let page = PageId(page);
    let take = move |keystroke: &Keystroke, down: bool, cx: &mut App| {
        if handover_queue::capture_keystroke(page, keystroke, down) {
            cx.stop_propagation();
        } else if let Some(send) = &send {
            send(keystroke, down, cx);
            cx.stop_propagation();
        }
    };
    let take_up = take.clone();
    div()
        .id(id)
        .test_support()
        .track_focus(focus)
        .size_full()
        .on_key_down(move |event: &KeyDownEvent, _window, cx| take(&event.keystroke, true, cx))
        .on_key_up(move |event: &KeyUpEvent, _window, cx| take_up(&event.keystroke, false, cx))
        .children(image.map(|image| {
            img(ImageSource::Render(image))
                .size_full()
                .object_fit(ObjectFit::Fill)
        }))
        .into_any_element()
}

/// A rendered Observer frame as an image GPUI draws (GPUI keeps BGRA in its RGBA buffer).
pub(crate) fn observer_image(frame: conn_web::FrameSnapshot) -> Option<Arc<RenderImage>> {
    if !conn_panel_browser::handover_observer::rendered(&frame) {
        return None;
    }
    let buffer = image::RgbaImage::from_raw(frame.width, frame.height, frame.bgra)?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(buffer)])))
}
