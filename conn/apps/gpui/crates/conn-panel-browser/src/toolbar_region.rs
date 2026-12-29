//! A Browser panel's toolbar as a view of its own, drawn again only when the panel changes.

use conn_ui::overlay::{self, Covers};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Context, Entity, StyleRefinement, Subscription, WeakEntity, Window, canvas, div, px,
};

/// The toolbar of panel `P`. GPUI reuses what it drew until the panel is notified, so a page that
/// only paints frames (they notify [`PageFrames`]) does not build the controls again.
pub(crate) struct ToolbarRegion<P: 'static> {
    panel: WeakEntity<P>,
    draw: fn(&mut P, &mut Window, &mut Context<'_, P>) -> AnyElement,
    /// Where the toolbar's popups reach, for the frames that reuse them.
    covers: Covers,
    #[cfg(test)]
    pub(crate) renders: usize,
    _panel_changed: Subscription,
}

impl<P: 'static> ToolbarRegion<P> {
    pub(crate) fn new(
        panel: &Entity<P>,
        draw: fn(&mut P, &mut Window, &mut Context<'_, P>) -> AnyElement,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        Self {
            panel: panel.downgrade(),
            draw,
            covers: Covers::in_frame(),
            #[cfg(test)]
            renders: 0,
            _panel_changed: cx.observe(panel, |_, _, cx| cx.notify()),
        }
    }

    /// The toolbar, `height` tall and as wide as its panel.
    pub(crate) fn element(region: &Entity<Self>, height: f32, cx: &gpui_kit::App) -> AnyElement {
        let covers = region.read(cx).covers.clone();
        let style = StyleRefinement::default().w_full().h(px(height));
        div()
            .relative()
            .w_full()
            .h(px(height))
            .flex_shrink_0()
            .child(region.clone().cached(style))
            .child(
                canvas(move |_, window, _| covers.replay(window), |_, (), _, _| {})
                    .absolute()
                    .size_0(),
            )
            .into_any_element()
    }
}

impl<P: 'static> Render for ToolbarRegion<P> {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        #[cfg(test)]
        {
            self.renders += 1;
        }
        self.covers.begin();
        let draw = self.draw;
        overlay::scoped(&self.covers, || {
            self.panel
                .update(cx, |panel, cx| draw(panel, window, cx))
                .unwrap_or_else(|_| div().into_any_element())
        })
    }
}

/// Draws nothing. Notified for a new frame of the page, it repaints the panel it is in without
/// saying that the panel changed.
#[derive(Default)]
pub(crate) struct PageFrames {
    #[cfg(test)]
    pub(crate) renders: usize,
}

impl Render for PageFrames {
    fn render(&mut self, _: &mut Window, _: &mut Context<'_, Self>) -> impl IntoElement {
        #[cfg(test)]
        {
            self.renders += 1;
        }
        gpui_kit::Empty
    }
}
