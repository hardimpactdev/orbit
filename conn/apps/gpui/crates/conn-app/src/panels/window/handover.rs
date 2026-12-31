//! A panel window's part in an update handover ([`crate::handover`]).
//!
//! The outgoing app lists the pages of each window by the id of their panel. In the new copy a
//! window of the same group stands under its counterpart and makes no page while the old process
//! runs: the live Observer frame of the page that shows stands in for it, and takes its keys. Once
//! that process is gone each panel takes over exactly the page listed for it, hidden ones too, and
//! the frame goes as soon as the page is there. A page whose panel is not in the window is nobody's.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use conn_panel_browser::handover_observer::{HandoverPage, PageId};
use conn_panel_browser::handover_queue;
use conn_state::{RightPanelTab, WindowPanel, WindowPanelId};
use conn_web::ipc::ProcessIncarnation;
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, Context, FocusHandle, RenderImage, Task, Window, div, px};

use super::{Page, PanelWindow, chrome};
use crate::handover::cutover::{HandoverPageBinding, PageOwner};
use crate::handover::{self, VIEW_CLAIM_TIMEOUT};
use crate::panels::handover_pages::{SendKey, observed_page};

/// How often a window looks whether the pages it takes over are there.
const MOUNT_POLL: Duration = Duration::from_millis(15);

/// What a window of the new copy takes over, until all of it is there.
pub(super) struct Carried {
    /// The browser host the pages are in.
    host: Option<ProcessIncarnation>,
    /// The profile whose pages they are (see [`super::WindowLinks::scope`]).
    scope: Option<i64>,
    pages: HashMap<WindowPanelId, CarriedPage>,
    /// GO came, or the old process went: what it wrote last is on disk.
    settled: bool,
    /// The stand-in's focus: keys typed into it are kept for its page.
    focus: FocusHandle,
    /// Waits for the pages, then lets their stand-ins go.
    mounting: Option<Task<()>>,
}

struct CarriedPage {
    page: u64,
    /// It had its window's keyboard.
    focused: bool,
    /// Its newest Observer frame.
    image: Option<Arc<RenderImage>>,
}

/// What a panel takes over in place of making a page.
pub(super) struct LeftPage {
    pub(super) host: ProcessIncarnation,
    pub(super) page: PageId,
    pub(super) focused: bool,
}

/// What a window holds that an update by itself would cut off.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct WindowBusy {
    /// A running query or SQL that is not saved.
    pub(crate) database: bool,
    /// A live screen.
    pub(crate) device_stream: bool,
    /// An open menu, list, form or question.
    pub(crate) overlay: bool,
}

impl Page {
    fn handover_page(&self, cx: &App) -> Option<HandoverPage> {
        match self {
            Self::Browser(page) => page.read(cx).handover_page(),
            Self::Web { host, .. } => host.read(cx).handover_page(cx),
            #[cfg(feature = "panel-database")]
            Self::Database(_) => None,
            Self::Device(_) => None,
        }
    }

    fn has_keyboard(&self, window: &Window, cx: &App) -> bool {
        match self {
            Self::Browser(page) => page.read(cx).page_has_keyboard(window),
            Self::Web { host, .. } => host.read(cx).page_has_keyboard(window, cx),
            #[cfg(feature = "panel-database")]
            Self::Database(_) => false,
            Self::Device(_) => false,
        }
    }

    fn focus(&self, window: &mut Window, cx: &mut App) {
        match self {
            Self::Browser(page) => page.update(cx, |page, cx| page.focus_page(window, cx)),
            Self::Web { host, .. } => host.update(cx, |host, cx| host.focus_page(window, cx)),
            #[cfg(feature = "panel-database")]
            Self::Database(_) => {}
            Self::Device(_) => {}
        }
    }

    fn busy(&self, cx: &App) -> WindowBusy {
        match self {
            Self::Browser(page) => WindowBusy {
                overlay: page.read(cx).overlay_open(),
                ..WindowBusy::default()
            },
            Self::Web { .. } => WindowBusy::default(),
            #[cfg(feature = "panel-database")]
            Self::Database(page) => WindowBusy {
                database: page.read(cx).has_active_or_unsaved_query(cx),
                overlay: page.read(cx).overlay_open(),
                ..WindowBusy::default()
            },
            Self::Device(page) => WindowBusy {
                device_stream: page.read(cx).has_active_stream(),
                overlay: page.read(cx).overlay_open(),
                ..WindowBusy::default()
            },
        }
    }
}

impl PanelWindow {
    // The outgoing app.

    /// Every page of the bound profile, in tab order, by its panel. The one on screen is visible.
    pub(crate) fn handover_pages(
        &self,
        window: &Window,
        cx: &App,
    ) -> Vec<(HandoverPageBinding, HandoverPage)> {
        let Some(group) = self.group(cx) else {
            return Vec::new();
        };
        let shown = group.active().id();
        let live = |panel: &WindowPanel| {
            let page = self.pages.get(panel.id())?;
            let live = page.handover_page(cx)?;
            let visible = self.on_screen && panel.id() == shown;
            let binding = HandoverPageBinding {
                owner: PageOwner::WindowPanel {
                    panel: panel.id().clone(),
                },
                page: live.page.0,
                focused: visible && page.has_keyboard(window, cx),
                visible,
            };
            Some((binding, live))
        };
        group.panels().iter().filter_map(live).collect()
    }

    fn all_pages(&self) -> impl Iterator<Item = &Page> {
        let parked = self
            .parked
            .values()
            .flat_map(|parked| parked.pages.values());
        self.pages.values().chain(parked)
    }

    /// How many pages in the browser host this window holds, for every profile.
    pub(crate) fn live_pages(&self, cx: &App) -> usize {
        self.all_pages()
            .filter(|page| page.handover_page(cx).is_some())
            .count()
    }

    /// What this window holds that an update by itself would cut off, put away or not.
    pub(crate) fn busy(&self, cx: &App) -> WindowBusy {
        let menu = WindowBusy {
            overlay: self.add_menu_open || self.tab_menu.is_some(),
            ..WindowBusy::default()
        };
        self.all_pages()
            .map(|page| page.busy(cx))
            .fold(menu, |all, page| WindowBusy {
                database: all.database || page.database,
                device_stream: all.device_stream || page.device_stream,
                overlay: all.overlay || page.overlay,
            })
    }

    // The new copy.

    /// Whether a panel of `kind` may make its page now. While the old process runs none may, but
    /// for a Database once what that process saved last is on disk: it needs no browser.
    pub(super) fn may_make(&self, kind: &RightPanelTab) -> bool {
        !handover::outgoing_alive()
            || *kind == RightPanelTab::Database
                && self.carried.as_ref().is_some_and(|carried| carried.settled)
    }

    /// Takes the pages of `bindings` that belong to this window's panels, in place of those it was
    /// told before. A frame of the same page stays. `settled`: GO said so, or the old process went.
    pub(crate) fn carry(
        &mut self,
        host: Option<ProcessIncarnation>,
        scope: Option<i64>,
        bindings: &[HandoverPageBinding],
        settled: bool,
        cx: &mut Context<'_, Self>,
    ) {
        let mut before = self.carried.take();
        let mut pages = HashMap::new();
        for binding in bindings {
            let PageOwner::WindowPanel { panel } = &binding.owner else {
                continue;
            };
            if self.panel(panel, cx).is_none() {
                continue;
            }
            let image = before
                .as_mut()
                .and_then(|before| before.pages.remove(panel))
                .filter(|before| before.page == binding.page)
                .and_then(|before| before.image);
            pages.insert(
                panel.clone(),
                CarriedPage {
                    page: binding.page,
                    focused: binding.focused,
                    image,
                },
            );
        }
        self.carried = Some(Carried {
            host,
            scope,
            pages,
            settled,
            focus: before.map_or_else(|| cx.focus_handle(), |before| before.focus),
            mounting: None,
        });
        cx.notify();
    }

    /// Paints `image`, a rendered Observer frame of `page`, in place of panel `panel`'s page.
    pub(crate) fn set_observer_frame(
        &mut self,
        panel: &WindowPanelId,
        page: u64,
        image: Arc<RenderImage>,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(carried) = self
            .carried
            .as_mut()
            .and_then(|carried| carried.pages.get_mut(panel))
            .filter(|carried| carried.page == page)
        else {
            return;
        };
        if let Some(previous) = carried.image.replace(image) {
            cx.defer(move |cx| cx.drop_image(previous, None));
        }
        cx.notify();
    }

    /// Whether a frame of `page` stands in for panel `panel`.
    pub(crate) fn paints(&self, panel: &WindowPanelId, page: u64) -> bool {
        self.carried
            .as_ref()
            .and_then(|carried| carried.pages.get(panel))
            .is_some_and(|carried| carried.page == page && carried.image.is_some())
    }

    /// Gives the stand-in the keyboard when its page had it in the outgoing app's window.
    pub(crate) fn focus_carried(&self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some(shown) = self.group(cx).map(|group| group.active().id().clone()) else {
            return;
        };
        if let Some(carried) = &self.carried
            && carried.pages.get(&shown).is_some_and(|page| page.focused)
        {
            window.focus(&carried.focus, cx);
        }
    }

    /// Shows the bar's buttons as the group says, which GO can have changed.
    pub(crate) fn follow_bar(&self, window: &Window, cx: &App) {
        if let Some(group) = self.group(cx) {
            crate::window_buttons::set_shown(window, !group.bar_hidden());
        }
    }

    /// What panel `id` takes over, in the profile whose page it is.
    pub(super) fn left_page(&self, id: &WindowPanelId) -> Option<LeftPage> {
        let carried = self.carried.as_ref()?;
        let page = carried.pages.get(id)?;
        (carried.scope == self.links.scope).then_some(LeftPage {
            host: carried.host?,
            page: PageId(page.page),
            focused: page.focused,
        })
    }

    /// What stands in for panel `panel`'s page until it is there. `None` when nothing has to.
    pub(super) fn stand_in(
        &self,
        panel: &WindowPanel,
        cx: &Context<'_, Self>,
    ) -> Option<AnyElement> {
        let carried = self.carried.as_ref()?;
        let page = carried.pages.get(panel.id())?;
        let surface = observed_page(
            "panel-window-handover-observer",
            &carried.focus,
            page.page,
            page.image.clone(),
            self.send_to_page(panel.id(), cx),
        );
        // The frame is the page's, without the browser's own bar over it.
        let bar = match panel.kind() {
            RightPanelTab::Browser => chrome::BAR_HEIGHT_PX,
            _ => 0.0,
        };
        Some(
            div()
                .absolute()
                .top(px(bar))
                .left_0()
                .right_0()
                .bottom_0()
                .occlude()
                .child(surface)
                .into_any_element(),
        )
    }

    /// Sends keys to panel `id`'s page while its stand-in still has the keyboard. `None` until the
    /// old process is gone.
    fn send_to_page(&self, id: &WindowPanelId, cx: &Context<'_, Self>) -> Option<SendKey> {
        if handover::outgoing_alive() {
            return None;
        }
        let (view, id) = (cx.weak_entity(), id.clone());
        Some(Rc::new(move |keystroke, down, cx| {
            let page = view.upgrade().and_then(|view| {
                let page = view.read(cx).pages.get(&id)?.handover_page(cx)?;
                page.client
            });
            if let Some(client) = page {
                handover_queue::send_keystroke(&client, keystroke, down);
            }
        }))
    }

    /// The old process is gone: every listed panel takes its page over, also one that is hidden,
    /// before the host or the panel service gives it up. A web panel that is not registered yet
    /// does when it is. What is not there after [`VIEW_CLAIM_TIMEOUT`] loads as after a restart.
    pub(crate) fn mount_carried(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if handover::outgoing_alive() || self.carried.is_none() {
            return;
        }
        if self.take_carried(false, window, cx) {
            return;
        }
        let mounting = cx.spawn_in(window, async move |this, cx| {
            let looks = VIEW_CLAIM_TIMEOUT.as_millis() / MOUNT_POLL.as_millis();
            for look in 1..=looks {
                cx.background_executor().timer(MOUNT_POLL).await;
                let done = this.update_in(cx, |this, window, cx| {
                    this.take_carried(look == looks, window, cx)
                });
                if done.unwrap_or(true) {
                    return;
                }
            }
        });
        if let Some(carried) = &mut self.carried {
            carried.mounting = Some(mounting);
        }
    }

    /// Makes the pages that take one over, and drops the stand-in of each that is there (of all of
    /// them when it is the `last` look). Whether none is left.
    fn take_carried(
        &mut self,
        last: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        let Some(group) = self.group(cx).cloned() else {
            self.carried = None;
            return true;
        };
        for panel in group.panels() {
            if self.left_page(panel.id()).is_some() {
                self.ensure_page(panel, window, cx);
            }
        }
        let Some(mut carried) = self.carried.take() else {
            return true;
        };
        let there: Vec<WindowPanelId> = carried
            .pages
            .keys()
            .filter(|id| {
                let page = self.pages.get(*id);
                last || self.panel(id, cx).is_none()
                    || page.is_some_and(|page| page.handover_page(cx).is_some())
            })
            .cloned()
            .collect();
        for id in there {
            let typed_into = carried.focus.is_focused(window) && group.active().id() == &id;
            if typed_into && let Some(page) = self.pages.get(&id) {
                page.focus(window, cx);
            }
            let left = carried.pages.remove(&id);
            if let Some(image) = left.and_then(|left| left.image) {
                cx.defer(move |cx| cx.drop_image(image, None));
            }
            cx.notify();
        }
        let done = carried.pages.is_empty();
        if !done {
            self.carried = Some(carried);
        }
        done
    }
}

#[cfg(test)]
impl PanelWindow {
    /// The page each panel holds in the browser host, in tab order.
    pub(crate) fn page_ids_for_test(&self, cx: &App) -> Vec<(WindowPanelId, u64)> {
        let panels = self.group(cx).map(|group| group.panels().to_vec());
        let page = |panel: WindowPanel| {
            let page = self.pages.get(panel.id())?.handover_page(cx)?;
            Some((panel.id().clone(), page.page.0))
        };
        panels.into_iter().flatten().filter_map(page).collect()
    }

    /// The window's own focus, which no page has.
    pub(crate) fn focus_for_test(&self) -> FocusHandle {
        self.focus.clone()
    }

    /// Whether the stand-in has the window's keyboard.
    pub(crate) fn stand_in_focused_for_test(&self, window: &Window) -> bool {
        self.carried
            .as_ref()
            .is_some_and(|carried| carried.focus.is_focused(window))
    }
}
