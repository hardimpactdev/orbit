//! The new-thread composer's machine picker: a chip beside the model trigger that names the
//! machine the draft launches on, and the menu of the fleet's machines it can move to.
//!
//! The app decides what is listed and what a pick does (`app/draft_machine.rs`). The composer
//! locks the chip while the draft holds files, since a file's upload id is only known to the
//! server it went to.

use conn_theme::Tokens;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, div, px,
};

use super::super::color::{hsla, hsla_alpha};
use super::super::icons;
use super::footer::{
    FOOTER_CONTROL_HEIGHT_PX, FOOTER_CONTROL_RADIUS_PX, GIVES_WAY_FIRST, ICON_ONLY_CHIP_PX,
    popover_surface,
};
use super::{Composer, ComposerEvent};
use crate::a11y::ConnA11yExt as _;
use crate::panels::chrome::{self, ConnTooltipExt as _, FloatingSurfaceExt as _};

/// The most room a machine's name takes in the chip.
const CHIP_LABEL_MAX_PX: f32 = 120.0;
const MENU_WIDTH_PX: f32 = 240.0;
const MENU_MAX_HEIGHT_PX: f32 = 280.0;
const LOCKED_REASON: &str = "Remove the attached files to switch machines";

/// How a machine stands for a new thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MachineState {
    /// Connected here.
    Ready,
    /// Not connected here yet; picking it connects it.
    NotConnected,
    Connecting,
    /// Its connection was lost, or Orbit knows the machine is off.
    Offline,
    /// It refused or did not answer the last connection.
    Failed,
    /// The user turned its link off in Settings › Connections.
    TurnedOff,
    /// Orbit does not offer it (any more).
    Unavailable,
}

impl MachineState {
    /// Whether a draft can be put on the machine now.
    #[must_use]
    pub(crate) const fn selectable(self) -> bool {
        matches!(self, Self::Ready | Self::NotConnected | Self::Connecting)
    }

    /// What the menu and the chip's label say beside the name; nothing for a connected machine.
    #[must_use]
    const fn detail(self) -> Option<&'static str> {
        match self {
            Self::Ready => None,
            Self::NotConnected => Some("Not connected"),
            Self::Connecting => Some("Connecting"),
            Self::Offline => Some("Offline"),
            Self::Failed => Some("Couldn’t connect"),
            Self::TurnedOff => Some("Turned off"),
            Self::Unavailable => Some("Unavailable"),
        }
    }

    /// `name` with the state after it, as assistive technology and tooltips read it.
    fn describe(self, name: &str) -> String {
        match self.detail() {
            Some(detail) => format!("{name}, {}", detail.to_lowercase()),
            None => name.to_owned(),
        }
    }
}

/// One fleet machine in the menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MachineChoice {
    pub(crate) server_id: String,
    pub(crate) label: String,
    pub(crate) icon: &'static str,
    pub(crate) state: MachineState,
}

/// The open draft's machine and the ones it can move to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MachinePicker {
    /// The Orbit server id of the draft's machine; empty while Orbit has not named the agent.
    pub(crate) selected: String,
    pub(crate) label: String,
    pub(crate) icon: &'static str,
    pub(crate) state: MachineState,
    /// Every Conn Server Node of the fleet.
    pub(crate) choices: Vec<MachineChoice>,
}

impl Composer {
    pub(crate) fn set_machine_picker(
        &mut self,
        picker: Option<MachinePicker>,
        cx: &mut Context<'_, Self>,
    ) {
        if self.machine_picker == picker {
            return;
        }
        if picker.is_none() {
            self.machine_menu_open = false;
            self.machine_trigger_hovered = false;
        }
        self.machine_picker = picker;
        cx.notify();
    }

    /// The draft's files are on its machine, or its launch is under way.
    fn machine_locked(&self) -> bool {
        !self.attachments.is_empty() || self.submitting
    }

    fn toggle_machine_menu(&mut self, cx: &mut Context<'_, Self>) {
        self.machine_menu_open = !self.machine_menu_open && !self.machine_locked();
        cx.notify();
    }

    fn pick_machine(&mut self, server_id: &str, cx: &mut Context<'_, Self>) {
        self.machine_menu_open = false;
        cx.notify();
        if !self.machine_locked() {
            cx.emit(ComposerEvent::MachineSelected(server_id.to_owned()));
        }
    }

    /// The chip and, while open, its menu. `None` when there is no machine to choose.
    pub(super) fn render_machine_chip(
        &mut self,
        tokens: &Tokens,
        cx: &mut Context<'_, Self>,
    ) -> Option<AnyElement> {
        let locked = self.machine_locked();
        // A file dropped while the menu shows closes it.
        self.machine_menu_open &= !locked;
        let open = self.machine_menu_open;
        let picker = self.machine_picker.as_ref()?;
        let fg = hsla(tokens.foreground);
        let muted = hsla(tokens.muted_foreground);
        let hover_bg = chrome::hover_fill(tokens);
        let available = picker.state.selectable();
        let label_color = if open {
            fg
        } else if available {
            hsla_alpha(tokens.foreground, 0.80)
        } else {
            muted
        };
        let mut label = format!("Machine: {}", picker.state.describe(&picker.label));
        if !self.attachments.is_empty() {
            label = format!("{label}. {LOCKED_REASON}");
        }
        let chip = div()
            .id("composer-machine-chip")
            .test_support()
            .a11y_button("composer.machine", label.clone())
            .aria_expanded(open)
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .min_w_0()
            .overflow_hidden()
            .h(px(FOOTER_CONTROL_HEIGHT_PX))
            .pl(px(6.0))
            .pr(px(8.0))
            .rounded(px(FOOTER_CONTROL_RADIUS_PX))
            .text_size(px(13.0))
            .line_height(px(20.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(label_color)
            .when(open, |el| el.bg(hover_bg))
            .when(locked, |el| el.opacity(0.5))
            .when(!locked, |el| {
                el.cursor_pointer()
                    .hover(move |s| s.bg(hover_bg).text_color(fg))
                    .on_hover(cx.listener(|composer, hovered: &bool, _, _| {
                        composer.machine_trigger_hovered = *hovered;
                    }))
                    .on_click(cx.listener(|composer, _, _, cx| composer.toggle_machine_menu(cx)))
            })
            .conn_tooltip(label, tokens)
            .child(
                div()
                    .flex_none()
                    .child(icons::icon(picker.icon, 16.0, label_color)),
            )
            .child(
                div()
                    .min_w_0()
                    .max_w(px(CHIP_LABEL_MAX_PX))
                    .truncate()
                    .child(picker.label.clone()),
            );
        let mut slot = div()
            .relative()
            .flex()
            .flex_shrink(GIVES_WAY_FIRST)
            .min_w(px(ICON_ONLY_CHIP_PX))
            .child(chip);
        if open {
            slot = slot.child(
                conn_ui::overlay::deferred(
                    div()
                        .absolute()
                        .bottom_full()
                        .left_0()
                        .mb(px(4.0))
                        .on_mouse_down_out(cx.listener(|composer, _, _, cx| {
                            // The chip's own click closes the menu.
                            if !composer.machine_trigger_hovered {
                                composer.machine_menu_open = false;
                                cx.notify();
                            }
                        }))
                        .dismissed_by_press_on_sheet(|_, _| {})
                        .child(render_menu(picker, tokens, cx)),
                )
                .with_priority(conn_ui::chrome::MENU_LAYER_PRIORITY),
            );
        }
        Some(slot.into_any_element())
    }
}

fn render_menu(
    picker: &MachinePicker,
    tokens: &Tokens,
    cx: &mut Context<'_, Composer>,
) -> AnyElement {
    let fg = hsla(tokens.foreground);
    let muted = hsla(tokens.muted_foreground);
    let hover_bg = hsla(tokens.accent);
    let mut list = div()
        .id("composer-machine-list")
        .a11y_group("composer.machine.list", "Machines for this thread")
        .flex()
        .flex_col()
        .gap(px(2.0))
        .max_h(px(MENU_MAX_HEIGHT_PX))
        .overflow_y_scroll();
    for choice in &picker.choices {
        let selected = choice.server_id == picker.selected;
        let selectable = choice.state.selectable();
        let server_id = choice.server_id.clone();
        let color = if selectable { fg } else { muted };
        list = list.child(
            div()
                .id(SharedString::from(format!(
                    "composer-machine-{}",
                    choice.server_id
                )))
                .test_support()
                .a11y_button(
                    SharedString::from(format!("composer.machine.{}", choice.server_id)),
                    format!("Start on {}", choice.state.describe(&choice.label)),
                )
                .aria_selected(selected)
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .h(px(28.0))
                .px(px(8.0))
                .rounded(px(6.0))
                .text_size(px(13.0))
                .line_height(px(20.0))
                .text_color(color)
                .when(selectable, |el| {
                    el.cursor_pointer()
                        .hover(move |s| s.bg(hover_bg))
                        .on_click(cx.listener(move |composer, _, _, cx| {
                            composer.pick_machine(&server_id, cx);
                        }))
                })
                .when(!selectable, |el| el.opacity(0.6))
                .child(icons::icon(choice.icon, 16.0, muted))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(choice.label.clone()),
                )
                .children(choice.state.detail().map(|detail| {
                    div()
                        .flex_none()
                        .text_size(px(12.0))
                        .line_height(px(16.0))
                        .text_color(muted)
                        .child(detail)
                }))
                .when(selected, |el| el.child(icons::icon(icons::CHECK, 14.0, fg))),
        );
    }
    if picker.choices.is_empty() {
        list = list.child(
            div()
                .px(px(8.0))
                .py(px(4.0))
                .text_size(px(12.0))
                .line_height(px(16.0))
                .text_color(muted)
                .child("Orbit lists no machines"),
        );
    }
    popover_surface("composer-machine-menu", tokens)
        .w(px(MENU_WIDTH_PX))
        .child(
            div()
                .px(px(8.0))
                .py(px(4.0))
                .text_size(px(12.0))
                .line_height(px(16.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(muted)
                .child("Machine"),
        )
        .child(list)
        .into_any_element()
}
