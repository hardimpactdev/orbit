//! Single-pass layout shell for the chat timeline and floating composer lane.
//!
//! The timeline `List` fills the entire chat pane behind the floating composer, while the
//! scrollbar, jump pill, and composer lane stack in a flex column above it. Measuring the
//! composer lane inside `prepaint` *before* prepainting the timeline gives `EndSpacer` and the
//! message lane width the exact current frame's geometry with zero frame-to-frame feedback loop.
//! It also lets [`super::viewport::TimelineViewport`] commit its pending diff at the frame
//! boundary, so GPUI's painted wheel listener always operates on the exact tree it painted.
//!
//! A row shows, and takes the pointer, only down to the composer or what is attached above it
//! ([`ShownRow`]): the space around and between them is the thread's card, whose dark fill is
//! translucent and could not hide a message. The list itself reaches under them, so the wheel
//! scrolls it from anywhere in the thread.

use std::cell::Cell;
use std::rc::Rc;

use gpui_kit::{
    AnyElement, App, Bounds, ContentMask, Display, Element, ElementId, FlexDirection,
    GlobalElementId, InspectorElementId, IntoElement, LayoutId, Pixels, Position, Size, Style,
    Window, px,
};

type PrepaintHook = Box<dyn FnOnce(Bounds<Pixels>, Option<Bounds<Pixels>>, &mut Window, &mut App)>;

/// Root layout element for the chat pane: full-bleed timeline beneath an in-flow column holding
/// the above-composer chrome (scrollbar + jump pill) and the optional bottom composer lane.
pub(super) struct TimelineStack {
    timeline: AnyElement,
    above_composer: AnyElement,
    composer_lane: Option<AnyElement>,
    overlays: Vec<AnyElement>,
    on_prepaint: Option<PrepaintHook>,
}

impl TimelineStack {
    pub(super) fn new(
        timeline: impl IntoElement,
        above_composer: impl IntoElement,
        composer_lane: Option<AnyElement>,
        overlays: Vec<AnyElement>,
        on_prepaint: impl FnOnce(Bounds<Pixels>, Option<Bounds<Pixels>>, &mut Window, &mut App)
        + 'static,
    ) -> Self {
        Self {
            timeline: timeline.into_any_element(),
            above_composer: above_composer.into_any_element(),
            composer_lane,
            overlays,
            on_prepaint: Some(Box::new(on_prepaint)),
        }
    }
}

pub(super) struct TimelineStackLayout {
    timeline_id: LayoutId,
    composer_id: Option<LayoutId>,
}

impl Element for TimelineStack {
    type RequestLayoutState = TimelineStackLayout;
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let timeline_id = self.timeline.request_layout(window, cx);
        let above_id = self.above_composer.request_layout(window, cx);
        let composer_id = self
            .composer_lane
            .as_mut()
            .map(|lane| lane.request_layout(window, cx));
        let mut children = Vec::with_capacity(3 + self.overlays.len());
        children.push(timeline_id);
        children.push(above_id);
        if let Some(id) = composer_id {
            children.push(id);
        }
        for overlay in &mut self.overlays {
            children.push(overlay.request_layout(window, cx));
        }

        let style = Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            position: Position::Relative,
            size: Size::full(),
            min_size: Size {
                width: px(0.0).into(),
                height: px(0.0).into(),
            },
            ..Style::default()
        };
        let root_id = window.request_layout(style, children, cx);
        (
            root_id,
            TimelineStackLayout {
                timeline_id,
                composer_id,
            },
        )
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let list_bounds = window.layout_bounds(layout.timeline_id);
        let lane_bounds = layout.composer_id.map(|id| window.layout_bounds(id));
        if let Some(hook) = self.on_prepaint.take() {
            hook(list_bounds, lane_bounds, window, cx);
        }
        self.timeline.prepaint(window, cx);
        self.above_composer.prepaint(window, cx);
        if let Some(lane) = &mut self.composer_lane {
            lane.prepaint(window, cx);
        }
        for overlay in &mut self.overlays {
            overlay.prepaint(window, cx);
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.timeline.paint(window, cx);
        self.above_composer.paint(window, cx);
        if let Some(lane) = &mut self.composer_lane {
            lane.paint(window, cx);
        }
        for overlay in &mut self.overlays {
            overlay.paint(window, cx);
        }
    }
}

impl IntoElement for TimelineStack {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

/// A timeline row that shows and takes the pointer only in `shown`, which is measured before any
/// row is prepainted. What a row defers (a menu, a popover) is not held to it.
pub(super) struct ShownRow {
    row: AnyElement,
    shown: Rc<Cell<Bounds<Pixels>>>,
}

impl ShownRow {
    pub(super) fn new(row: AnyElement, shown: Rc<Cell<Bounds<Pixels>>>) -> Self {
        Self { row, shown }
    }
}

impl Element for ShownRow {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        (self.row.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let bounds = self.shown.get();
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            self.row.prepaint(window, cx);
        });
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let bounds = self.shown.get();
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            self.row.paint(window, cx);
        });
    }
}

impl IntoElement for ShownRow {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}
