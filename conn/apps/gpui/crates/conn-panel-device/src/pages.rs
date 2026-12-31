//! The Devices pages while no device or screen is open: "Turn on a Mac", the list, Manage and what a platform needs.
//!
//! Each is drawn from the Hub's registry ([`super::macs`]) with the primitives in [`super::layout`]. A Mac's Screen
//! comes first in its section, then its simulators and emulators. The list's bar is a search over it.

use std::time::{SystemTime, UNIX_EPOCH};

use conn_client::device_hub::{DevicePlatform, RelayDevice};
use conn_orbit::fleet::{DevicePlatformStatus, NodeSwitches, OrbitFleetNode};
use conn_ui::a11y::ConnA11yExt as _;
use conn_ui::chrome::{self, BarButtonState, ConnTooltipExt as _, UI_LINE_HEIGHT_PX, UI_TEXT_PX};
use conn_ui::color::to_hsla;
use conn_ui::icons::superhero_icon;
use conn_ui::theme::MONO_FONT;
use gpui_kit::TestSupportExt as _;
use gpui_kit::component::input::Escape;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Context, Div, Focusable as _, FontWeight, MouseButton, Window, div, px,
};

use super::DevicePanel;
use super::fleet::{Page, REFUSED};
use super::layout::{
    APPLE, Card, Kind, Label, Look, Palette, TEXT_X_PX, TOP_LINE_PAD_PX, button, card_stack,
    centered_page, copy, large_tile, note, page, page_note, platform_icon, progress_bar, row,
    row_title, section, section_header, status_label, status_line, status_row, switch, tile, title,
    toolbar,
};
use super::macs::{self, Need, Setup, Status, Tone};
use super::search::Search;
use super::ui::{
    DeviceMenuEntry, DeviceMenuRow, MenuAnchor, busy_button, device_dropdown_menu, enabled,
    icon_button,
};

pub(super) const SEARCH: &str = "Search devices";
const SPINNER: &str = "superhero/spinner.svg";
const WHO_CAN: &str = "Only a device with Hub access can change these switches.";

/// A Mac's switches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Switch {
    Screen,
    Simulators,
    Agents,
}

impl Switch {
    const fn is_on(self, mac: &OrbitFleetNode) -> bool {
        match self {
            Self::Screen => mac.remote_control_enabled,
            Self::Simulators => mac.devices_enabled,
            Self::Agents => mac.devices_allow_agents,
        }
    }

    const fn id(self) -> &'static str {
        match self {
            Self::Screen => "screen",
            Self::Simulators => "simulators",
            Self::Agents => "agents",
        }
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Screen => "Screen",
            Self::Simulators => "Simulators",
            Self::Agents => "Allow agents to use devices",
        }
    }

    fn set(self, on: bool) -> NodeSwitches {
        let mut switches = NodeSwitches::default();
        *match self {
            Self::Screen => &mut switches.remote_control,
            Self::Simulators => &mut switches.devices,
            Self::Agents => &mut switches.devices_allow_agents,
        } = Some(on);
        switches
    }
}

fn now_ms() -> i64 {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
}

/// `Online`, or since when not.
fn presence(mac: &OrbitFleetNode) -> (Tone, String) {
    if mac.online {
        (Tone::Success, "Online".to_owned())
    } else {
        let seen = macs::last_seen(mac, now_ms());
        (Tone::Warning, format!("Offline · last seen {seen}"))
    }
}

impl DevicePanel {
    /// The page for what the fleet has now.
    pub(super) fn render_pages(&self, window: &Window, cx: &mut Context<'_, Self>) -> AnyElement {
        let palette = Palette::of(&self.tokens);
        let Some(macs) = &self.hub.macs else {
            return self.render_unread(&palette, window, cx);
        };
        match &self.hub.page {
            Page::Manage if !macs.is_empty() => self.render_manage(&palette, cx),
            Page::Need { node, need } if let Some(mac) = self.hub.mac(node) => {
                self.render_need(&palette, mac, *need, cx)
            }
            _ if macs::is_first_run(macs) => self.render_first_run(&palette, window, cx),
            _ => self.render_list(&palette, window, cx),
        }
    }

    /// Before the registry was read. VMs the app already knows stay usable.
    fn render_unread(
        &self,
        palette: &Palette,
        window: &Window,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let (tone, icon, text) = match &self.hub.read_error {
            _ if self.hub.fleet.hub.is_none() => (
                Tone::Muted,
                "superhero/unplug.svg",
                "Conn is not connected to an Orbit Hub.",
            ),
            Some(error) if !self.hub.reading => {
                (Tone::Error, "superhero/error-circle.svg", error.as_str())
            }
            _ => (Tone::Muted, SPINNER, "Finding devices…"),
        };
        let mut card =
            Card::new(palette).row(status_row("device-registry", "Devices").child(status_line(
                palette,
                "device-registry-status",
                tone,
                icon,
                text.to_owned(),
            )));
        if tone == Tone::Error {
            let retry = Label {
                id: "device-retry".into(),
                spoken: "Retry".into(),
                icon: Some("superhero/refresh.svg"),
                text: "Retry",
            };
            card = card.row(
                status_row("device-registry-retry-row", "Try again").child(button(
                    palette,
                    Look::Plain,
                    retry,
                    &self.tokens,
                    self.hub.reading,
                    cx.listener(|panel, _, _, cx| panel.refresh(cx)),
                )),
            );
        }
        let searchable = self.lists_vms();
        let search = self.search(searchable, cx);
        let mut sections = vec![card.into_any_element()];
        let vms = self.render_vm_section(&search, cx);
        if vms.is_none() {
            sections.push(self.render_no_match(palette, cx));
        }
        sections.extend(vms);
        self.render_page(
            self.list_bar(searchable, window, cx),
            page("device-list", "Device list", sections),
        )
    }

    /// What leaves which rows. Where there is nothing to search, the words wait in the field.
    fn search(&self, searchable: bool, cx: &Context<'_, Self>) -> Search {
        if searchable {
            Search::new(&self.search.read(cx).value())
        } else {
            Search::default()
        }
    }

    fn render_no_match(&self, palette: &Palette, cx: &Context<'_, Self>) -> AnyElement {
        let query = self.search.read(cx).value();
        let text = format!("No devices match “{}”", query.trim());
        page_note(palette, text.clone())
            .id("device-no-match")
            .a11y(gpui_kit::Role::Status, "panel.device-no-match", text)
            .test_support()
            .into_any_element()
    }

    /// The bar over the list: its search, Refresh and Manage.
    fn list_bar(
        &self,
        searchable: bool,
        window: &Window,
        cx: &mut Context<'_, Self>,
    ) -> impl IntoElement + use<> {
        let tokens = &self.tokens;
        let glass = "superhero/search.svg";
        let field = if searchable {
            let focused = self.search.focus_handle(cx).is_focused(window);
            let clear = (!self.search.read(cx).value().is_empty()).then(|| {
                icon_button(
                    "device-search-clear",
                    "panel.device-search-clear",
                    "superhero/close.svg",
                    "Clear search",
                    tokens,
                    BarButtonState::Idle,
                    cx.listener(|panel, _, window, cx| {
                        panel.search.update(cx, |input, cx| {
                            input.set_value("", window, cx);
                            input.focus(window, cx);
                        });
                        cx.notify();
                    }),
                )
                .test_support()
                .into_any_element()
            });
            let input = chrome::bar_input(&self.search).aria_label(SEARCH);
            chrome::bar_field(tokens, focused, glass, input, clear)
                .id("device-search")
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|panel, _, window, cx| {
                        panel.search.update(cx, |input, cx| input.focus(window, cx));
                    }),
                )
                .capture_action(cx.listener(|panel, _: &Escape, window, cx| {
                    panel
                        .search
                        .update(cx, |input, cx| input.set_value("", window, cx));
                    window.blur(cx);
                    cx.stop_propagation();
                    cx.notify();
                }))
                .test_support()
                .into_any_element()
        } else {
            let hint = div()
                .truncate()
                .text_color(to_hsla(tokens.muted_foreground))
                .child(SEARCH);
            chrome::bar_field(tokens, false, glass, hint, None)
                .id("device-search")
                .a11y_group("panel.device-search", "Search devices, nothing to search")
                .opacity(0.5)
                .test_support()
                .into_any_element()
        };

        let (id, ax_id, label) = ("device-refresh", "panel.device-refresh", "Refresh devices");
        let refresh = if self.hub.reading {
            busy_button(id, ax_id, label, tokens)
        } else {
            icon_button(
                id,
                ax_id,
                "superhero/refresh.svg",
                label,
                tokens,
                BarButtonState::Idle,
                cx.listener(|panel, _, _, cx| panel.refresh(cx)),
            )
        };
        let mut group = chrome::bar_group(tokens).child(refresh.test_support());
        if !self.hub.macs().is_empty() {
            group = group.child(self.manage_button("device-manage", !self.drops_words(), cx));
        }
        toolbar(tokens, "Devices toolbar", false)
            .child(field)
            .child(group)
    }

    /// Opens Manage, in a bar's container.
    fn manage_button(
        &self,
        id: &'static str,
        words: bool,
        cx: &mut Context<'_, Self>,
    ) -> impl IntoElement + use<> {
        icon_button(
            id,
            format!("panel.{id}"),
            "superhero/settings.svg",
            "Manage device nodes",
            &self.tokens,
            BarButtonState::Idle,
            cx.listener(|panel, _, _, cx| panel.show_page(Page::Manage, cx)),
        )
        .when(words, |el| el.px(px(8.0)).gap(px(6.0)).child("Manage"))
        .test_support()
    }

    fn render_page(&self, toolbar: impl IntoElement, page: impl IntoElement) -> AnyElement {
        v_flex()
            .size_full()
            .min_h_0()
            .child(toolbar)
            .child(page)
            .into_any_element()
    }

    /// Opens `target`.
    fn page_button(
        &self,
        palette: &Palette,
        label: Label,
        target: Page,
        cx: &mut Context<'_, Self>,
    ) -> impl IntoElement + use<> {
        button(
            palette,
            Look::Plain,
            label,
            &self.tokens,
            false,
            cx.listener(move |panel, _, _, cx| panel.show_page(target.clone(), cx)),
        )
    }

    fn back_button(&self, cx: &mut Context<'_, Self>) -> impl IntoElement + use<> {
        let (id, state) = ("device-back", BarButtonState::Idle);
        chrome::bar_loose_button(id, &self.tokens, state)
            .a11y_button("panel.device-back", "Back to devices")
            // Its icon starts 16 px from the panel's edge.
            .pl(px(12.0))
            .pr(px(8.0))
            .gap(px(6.0))
            .on_click(cx.listener(|panel, _, _, cx| panel.show_page(Page::List, cx)))
            .child(chrome::bar_icon(
                id,
                "superhero/chevron-left.svg",
                &self.tokens,
                state,
            ))
            .child("Devices")
            .test_support()
    }

    /// `mac`'s switch, showing what the Hub holds.
    fn mac_switch(
        &self,
        palette: &Palette,
        mac: &OrbitFleetNode,
        which: Switch,
        cx: &mut Context<'_, Self>,
    ) -> impl IntoElement + use<> {
        let on = which.is_on(mac);
        let node = mac.name.clone();
        switch(
            palette,
            format!("device-switch-{}-{node}", which.id()),
            format!("{} on {node}", which.name()),
            on,
            self.hub.writing.contains_key(&node),
            cx.listener(move |panel, _, _, cx| panel.write_switches(&node, which.set(!on), cx)),
        )
    }

    /// What the Hub answered to the last switch of `mac`, or that it has not yet.
    fn write_status(&self, palette: &Palette, mac: &OrbitFleetNode) -> Option<AnyElement> {
        let id = format!("device-switch-status-{}", mac.name);
        let line = if let Some(refused) = self.hub.refused.get(&mac.name) {
            let icon = "superhero/error-circle.svg";
            status_line(palette, id, Tone::Error, icon, refused.clone())
        } else if self.hub.writing.contains_key(&mac.name) {
            status_line(palette, id, Tone::Progress, SPINNER, "Saving in the Hub…")
        } else {
            return None;
        };
        Some(
            status_row(
                format!("device-switch-row-{}", mac.name),
                format!("{} switches", mac.name),
            )
            .child(line)
            .into_any_element(),
        )
    }

    /// A Mac's setup: what happens now, what with, and how far it is.
    fn setup_row(
        &self,
        palette: &Palette,
        mac: &OrbitFleetNode,
        setup: &Setup,
    ) -> impl IntoElement + use<> {
        let (tone, icon) = if setup.failed {
            (Tone::Error, "superhero/error-circle.svg")
        } else {
            (Tone::Progress, SPINNER)
        };
        let id = format!("device-setup-{}", mac.name);
        let text = format!("Simulators · {}", setup.title);
        status_row(format!("{id}-row"), "Simulators setup").child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap(px(8.0))
                .child(status_line(palette, id, tone, icon, text))
                .child(
                    v_flex()
                        .pl(px(24.0))
                        .gap(px(8.0))
                        .child(note(palette, setup.detail.clone()).font_family(MONO_FONT))
                        .when(!setup.failed, |el| {
                            el.child(note(
                                palette,
                                format!(
                                    "Orbit's user must be signed in on {}. After a login it goes on by itself.",
                                    mac.name
                                ),
                            ))
                            .child(progress_bar(palette, setup.starting))
                        }),
                ),
        )
    }

    /// "Turn on a Mac": both switches of every Mac, while all of them are off.
    fn render_first_run(
        &self,
        palette: &Palette,
        window: &Window,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let mut card = Card::new(palette);
        for mac in self.hub.macs() {
            let (tone, online) = presence(mac);
            let labeled = |which: Switch, cx: &mut Context<'_, Self>| {
                h_flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(note(palette, which.name()))
                    .child(self.mac_switch(palette, mac, which, cx))
            };
            let switches = h_flex()
                .flex_shrink_0()
                .gap(px(16.0))
                .child(labeled(Switch::Screen, cx))
                .child(labeled(Switch::Simulators, cx));
            card = card.row(
                row(format!("device-mac-{}", mac.name), mac.name.clone())
                    .flex_wrap()
                    .child(tile(palette, APPLE, Kind::Mac))
                    .child(
                        copy(palette, mac.name.clone())
                            .min_w(px(96.0))
                            .child(status_label(
                                palette,
                                format!("device-presence-{}", mac.name),
                                tone,
                                online,
                            )),
                    )
                    .child(switches),
            );
            if let Some(status) = self.write_status(palette, mac) {
                card = card.row(status);
            }
        }
        let hero = v_flex()
            .id("device-first-run")
            .a11y_group("panel.device-first-run", "Turn on a Mac")
            .w_full()
            .max_w(px(400.0))
            .mx_auto()
            .items_center()
            .gap(px(16.0))
            .child(large_tile(palette, "superhero/desktop.svg", Kind::Mac))
            .child(
                v_flex()
                    .items_center()
                    .gap(px(4.0))
                    .text_center()
                    .child(
                        div()
                            .text_size(px(16.0))
                            .line_height(px(24.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(to_hsla(palette.text))
                            .child("Turn on a Mac"),
                    )
                    .child(body(palette).child(
                        "Screen lets you see and control the Mac. Simulators runs iOS simulators \
                             and Android emulators on it, right beside your thread.",
                    )),
            )
            .child(card)
            .child(
                note(
                    palette,
                    format!(
                        "Orbit sets everything up. Simulators needs Xcode on that Mac. {WHO_CAN}"
                    ),
                )
                .text_center(),
            )
            .test_support();
        // The switches stay whatever is searched: only the VMs under them are.
        let searchable = self.lists_vms();
        let search = self.search(searchable, cx);
        let mut sections = self.render_problems(palette, cx);
        sections.push(hero.into_any_element());
        let vms = self.render_vm_section(&search, cx);
        if vms.is_none() {
            sections.push(self.render_no_match(palette, cx));
        }
        sections.extend(vms);
        self.render_page(
            self.list_bar(searchable, window, cx),
            centered_page("device-list", "Device list", sections),
        )
    }

    /// The list: every Mac that is on, then the VMs. One that is off is turned on under Manage.
    fn render_list(
        &self,
        palette: &Palette,
        window: &Window,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let macs = self.hub.macs();
        let searchable = !macs.is_empty() || self.lists_vms();
        let search = self.search(searchable, cx);
        let mut sections = self.render_problems(palette, cx);
        let mut groups: Vec<AnyElement> = macs
            .iter()
            .filter(|mac| macs::is_enabled(mac))
            .filter_map(|mac| self.render_mac(palette, mac, &search, cx))
            .collect();
        if macs.is_empty() && !search.is_on() {
            let text = "No Macs in your Orbit fleet. Add one in Orbit to use its screen and simulators here.";
            groups.push(
                Card::new(palette)
                    .row(
                        row("device-empty", text)
                            .child(tile(palette, APPLE, Kind::Mac))
                            .child(note(palette, text).flex_1().min_w_0()),
                    )
                    .into_any_element(),
            );
        }
        groups.extend(self.render_vm_section(&search, cx));
        if groups.is_empty() {
            groups.push(self.render_no_match(palette, cx));
        }
        sections.extend(groups);
        self.render_page(
            self.list_bar(searchable, window, cx),
            page("device-list", "Device list", sections),
        )
    }

    /// Why the thread's last device is not open and what the last read of the registry met.
    fn render_problems(&self, palette: &Palette, cx: &mut Context<'_, Self>) -> Vec<AnyElement> {
        let mut sections = Vec::new();
        if let Some(notice) = self.notice() {
            sections.push(self.render_notice(
                palette,
                "device-notice",
                notice.to_owned(),
                true,
                cx,
            ));
        }
        if let Some(error) = &self.hub.read_error {
            sections.push(self.render_notice(
                palette,
                "device-read-error",
                error.clone(),
                false,
                cx,
            ));
        }
        sections
    }

    fn render_notice(
        &self,
        palette: &Palette,
        id: &'static str,
        text: String,
        dismiss: bool,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let line = status_line(palette, id, Tone::Error, "superhero/error-circle.svg", text);
        Card::new(palette)
            .row(
                status_row(format!("{id}-row"), "Notice")
                    .child(div().flex_1().min_w_0().child(line))
                    .when(dismiss, |el| {
                        el.child(
                            icon_button(
                                "device-notice-dismiss",
                                "panel.device-notice-dismiss",
                                "superhero/close.svg",
                                "Dismiss",
                                &self.tokens,
                                BarButtonState::Idle,
                                cx.listener(|panel, _, _, cx| panel.dismiss_notice(cx)),
                            )
                            // Beside one line of text it makes the row no higher.
                            .my(px(-4.0)),
                        )
                    }),
            )
            .into_any_element()
    }

    /// One Mac that is on: its status and menu over what it serves, still needs or is doing. `None` when `search` leaves
    /// none of it. A refusal and an error stay, whatever is searched.
    fn render_mac(
        &self,
        palette: &Palette,
        mac: &OrbitFleetNode,
        search: &Search,
        cx: &mut Context<'_, Self>,
    ) -> Option<AnyElement> {
        let name = &mac.name;
        let tools = self.hub.tools(name);
        let status = macs::mac_status(mac, tools);
        let current = self.hub.fleet.current_node.as_deref() == Some(name);
        let place = if current { "this thread" } else { "" };
        let found = |said: &[&str]| search.finds(&[&[name, place], said].concat());

        let mut card = Card::new(palette);
        if let Some(status) = self.write_status(palette, mac)
            && (self.hub.refused.contains_key(name) || found(&["Screen Simulators", "Saving"]))
        {
            card = card.row(status);
        }
        if mac.online {
            for need in macs::needs(mac) {
                let kind = device_kind(need.platform());
                if found(&[kind, need.title(), need.missing(), need_status(need)]) {
                    card = card.row(self.need_row(palette, mac, need, cx));
                }
            }
            if mac.remote_control_enabled && found(&["Screen", SCREEN_KIND, self.screen_state(mac)])
            {
                card = card.row(self.screen_row(palette, mac, cx));
            }
            if let Some(setup) = macs::setup(mac, tools) {
                if setup.failed || found(&["Simulators", "Setting up", &setup.title]) {
                    card = card.row(self.setup_row(palette, mac, &setup));
                }
            } else if mac.devices_enabled && !macs::serves_any(mac) && macs::needs(mac).is_empty() {
                let status = macs::simulators_status(mac, tools);
                if found(&["Simulators", status.label]) {
                    let text = format!("Simulators · {}", status.label);
                    let id = format!("device-simulators-{name}");
                    let icon = "superhero/phone.svg";
                    card = card.row(
                        status_row(format!("{id}-row"), "Simulators").child(status_line(
                            palette,
                            id,
                            status.tone,
                            icon,
                            text,
                        )),
                    );
                }
            }
            for device in self.device_rows(palette, mac, None, search, cx) {
                card = card.row(device);
            }
        } else {
            let seen = format!("Last seen {}", macs::last_seen(mac, now_ms()));
            let resumes = macs::resumes(mac);
            let mut said = vec!["Offline", seen.as_str(), resumes.as_str()];
            if mac.remote_control_enabled {
                said.extend(["Screen", SCREEN_KIND]);
            }
            if mac.devices_enabled {
                said.extend([DevicePlatform::Ios, DevicePlatform::Android].map(device_kind));
            }
            if found(&said) {
                card = card.row(
                    row(format!("device-offline-{name}"), seen.clone())
                        .child(tile(palette, "superhero/unplug.svg", Kind::Problem))
                        .child(copy(palette, seen).child(note(palette, resumes))),
                );
            }
        }
        if card.is_empty() {
            return None;
        }
        let header = section_header(palette, Some(APPLE), name.clone())
            .when(current, |el| el.child(note(palette, place)))
            .child(status_label(
                palette,
                format!("device-status-{name}"),
                status.tone,
                status.label,
            ))
            .child(div().flex_1())
            .child(self.render_mac_menu(mac, cx));
        Some(section(
            format!("device-mac-{name}"),
            name.clone(),
            header,
            card,
        ))
    }

    /// The warning over a Mac's list. Everything under it works without what is missing.
    fn need_row(
        &self,
        palette: &Palette,
        mac: &OrbitFleetNode,
        need: Need,
        cx: &mut Context<'_, Self>,
    ) -> impl IntoElement + use<> {
        let platform = macs::platform_name(need.platform());
        let detail = match need {
            Need::Xcode => format!("Open it once on {} to finish setup.", mac.name),
            Need::AndroidSdk => format!("Set it up with Android Studio on {}.", mac.name),
        };
        let id = format!("device-fix-{platform}-{}", mac.name);
        let target = Page::Need {
            node: mac.name.clone(),
            need,
        };
        let fix = chrome::bar_button(id.clone(), &self.tokens, BarButtonState::Idle)
            .a11y_button(
                format!("panel.{id}"),
                format!("Fix {platform} on {}", mac.name),
            )
            .px(px(8.0))
            .on_click(cx.listener(move |panel, _, _, cx| panel.show_page(target.clone(), cx)))
            .child("Fix")
            .test_support();
        row(format!("device-need-{platform}-{}", mac.name), need.title())
            .child(tile(palette, "superhero/warning.svg", Kind::Problem))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(row_title(palette, need.title()))
                    .child(note(palette, detail)),
            )
            .child(chrome::bar_group(&self.tokens).child(fix))
    }

    /// What the Screen row of `mac` says.
    fn screen_state(&self, mac: &OrbitFleetNode) -> &'static str {
        if !macs::needs_permission(mac) && self.hub.is_local(&mac.name) {
            "This Mac"
        } else {
            macs::screen_status(mac).label
        }
    }

    /// The Mac's own desktop, opened in the Remote Control view.
    fn screen_row(
        &self,
        palette: &Palette,
        mac: &OrbitFleetNode,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        if macs::needs_permission(mac) {
            let detail = format!(
                "Allow Screen Recording and Accessibility for Orbit on {}.",
                mac.name
            );
            return row(
                format!("device-screen-{}", mac.name),
                "Screen needs permission",
            )
            .child(tile(palette, "superhero/warning.svg", Kind::Problem))
            .child(copy(palette, "Screen needs permission").child(note(palette, detail)))
            .into_any_element();
        }
        let state = self.screen_state(mac);
        let about = format!("{SCREEN_KIND} · {}", mac.name);
        let open = self.open_screen_button(format!("node:{}", mac.name), &mac.name, cx);
        row(
            format!("device-screen-{}", mac.name),
            format!("Screen, {about}, {state}"),
        )
        .conn_tooltip(about, &self.tokens)
        .child(tile(palette, "superhero/desktop.svg", Kind::Mac))
        .child(copy(palette, "Screen").child(note(palette, state).truncate()))
        .children(open)
        .into_any_element()
    }

    /// Opens the screen `key` of `name`, or `None` while the Hub does not list it as ready.
    pub(super) fn open_screen_button(
        &self,
        key: String,
        name: &str,
        cx: &mut Context<'_, Self>,
    ) -> Option<Div> {
        if !self.has_screen(&key) {
            return None;
        }
        let id = format!("vm-row-{key}");
        let open = icon_button(
            id.clone(),
            format!("panel.{id}"),
            "superhero/arrow-up-right.svg",
            format!("Open {name} screen"),
            &self.tokens,
            BarButtonState::Idle,
            cx.listener(move |panel, _, window, cx| panel.open_screen(&key, window, cx)),
        );
        Some(chrome::bar_group(&self.tokens).child(open.test_support()))
    }

    /// The Mac's simulators and emulators that `search` finds, running ones first; `only` keeps one platform. An error
    /// is always among them.
    fn device_rows(
        &self,
        palette: &Palette,
        mac: &OrbitFleetNode,
        only: Option<DevicePlatform>,
        search: &Search,
        cx: &mut Context<'_, Self>,
    ) -> Vec<AnyElement> {
        let name = &mac.name;
        if !macs::serves_any(mac) {
            return Vec::new();
        }
        let line = |tone: Tone, icon: &'static str, text: String| {
            let id = format!("device-inventory-{name}");
            status_row(format!("{id}-row"), "Simulators")
                .child(status_line(palette, id, tone, icon, text))
        };
        let current = self.hub.fleet.current_node.as_deref() == Some(name);
        let place = if current { "this thread" } else { "" };
        let found = |said: &[&str]| search.finds(&[&[name, place], said].concat());
        let inventory = self.hub.inventories.get(name);
        let mut rows = Vec::new();
        if let Some(error) = inventory.and_then(|inventory| inventory.error.clone()) {
            let icon = "superhero/error-circle.svg";
            rows.push(line(Tone::Error, icon, error).into_any_element());
        }
        let Some(devices) = inventory.and_then(|inventory| inventory.devices.as_ref()) else {
            let (icon, text) = if self.hub.fleet.refused {
                ("superhero/unplug.svg", REFUSED)
            } else {
                (SPINNER, "Finding devices…")
            };
            if rows.is_empty() && found(&["Simulators", text]) {
                rows.push(line(Tone::Muted, icon, text.to_owned()).into_any_element());
            }
            return rows;
        };
        let mut devices: Vec<&RelayDevice> = devices
            .iter()
            .filter(|device| {
                macs::serves(mac, device.platform)
                    && only.is_none_or(|only| only == device.platform)
            })
            .collect();
        devices.sort_by_cached_key(|device| (!device.running, device.name.to_ascii_lowercase()));
        let text = "No simulators or emulators yet. Create one on the Mac, then refresh.";
        if devices.is_empty() && rows.is_empty() && found(&["Simulators", text]) {
            rows.push(line(Tone::Muted, "superhero/phone.svg", text.to_owned()).into_any_element());
        }
        rows.extend(
            devices
                .into_iter()
                .filter(|device| {
                    let run = if device.running { "Running" } else { "Stopped" };
                    let kind = device_kind(device.platform);
                    found(&[&device.name, kind, run, self.device_state(name, device)])
                })
                .map(|device| self.device_row(palette, name, device, cx)),
        );
        rows
    }

    fn is_stopping(&self, node: &str, device: &RelayDevice) -> bool {
        self.hub
            .stopping
            .contains(&(node.to_owned(), device.id.clone()))
    }

    /// What the row of `device` says.
    fn device_state(&self, node: &str, device: &RelayDevice) -> &'static str {
        match device.running {
            _ if self.is_stopping(node, device) => "Powering off…",
            true => "Running",
            false => "Stopped",
        }
    }

    fn device_row(
        &self,
        palette: &Palette,
        node: &str,
        device: &RelayDevice,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let tokens = &self.tokens;
        let state = self.device_state(node, device);
        let stopping = self.is_stopping(node, device);
        let (text, icon) = if device.running {
            ("Open", "superhero/arrow-up-right.svg")
        } else {
            ("Start", "superhero/play.svg")
        };
        let id = format!("{node}-{}", device.id);
        let open = {
            let (id, label) = (
                format!("device-open-{id}"),
                format!("{text} {} on {node}", device.name),
            );
            let (node, device) = (node.to_owned(), device.clone());
            icon_button(
                id.clone(),
                format!("panel.{id}"),
                icon,
                label,
                tokens,
                enabled(!stopping),
                cx.listener(move |panel, _, _, cx| panel.select_device(&node, device.clone(), cx)),
            )
        };
        let off = device.running.then(|| {
            let id = format!("device-power-off-{id}");
            let (ax_id, label) = (
                format!("panel.{id}"),
                format!("Power off {} on {node}", device.name),
            );
            if stopping {
                return busy_button(id, ax_id, label, tokens).test_support();
            }
            let (node, device) = (node.to_owned(), device.clone());
            icon_button(
                id,
                ax_id,
                "superhero/power.svg",
                label,
                tokens,
                BarButtonState::Idle,
                cx.listener(move |panel, _, _, cx| panel.power_off(&node, &device, cx)),
            )
            .test_support()
        });
        let about = format!("{} · {node}", device_kind(device.platform));
        // The name is part of the row's identity: an emulator's ID is a port, and a press that began on one must not
        // reach the next one there after a refresh.
        row(
            format!("device-row-{id}-{}", device.name),
            format!("{}, {about}, {state}", device.name),
        )
        .conn_tooltip(about, tokens)
        .child(tile(
            palette,
            platform_icon(device.platform),
            Kind::Device(device.platform),
        ))
        .child(copy(palette, device.name.clone()).child(note(palette, state).truncate()))
        .child(
            chrome::bar_group(tokens)
                .children(off)
                .child(open.test_support()),
        )
        .into_any_element()
    }

    /// A Mac's ⋯ menu: agents as a checkmark, then each switch.
    fn render_mac_menu(&self, mac: &OrbitFleetNode, cx: &mut Context<'_, Self>) -> Div {
        let node = mac.name.clone();
        let open = self.hub.menu.as_ref() == Some(&node);
        let toggle = node.clone();
        let id = format!("device-menu-{node}");
        let trigger = icon_button(
            id.clone(),
            format!("panel.{id}"),
            "superhero/more-horizontal.svg",
            format!("{node} actions"),
            &self.tokens,
            if open {
                BarButtonState::Open
            } else {
                BarButtonState::Idle
            },
            cx.listener(move |panel, _, _, cx| panel.toggle_mac_menu(&toggle, cx)),
        )
        .aria_expanded(open)
        // The press would close the menu that the click toggles.
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .test_support();
        let anchor = div().relative().flex_shrink_0().child(trigger);
        if !open {
            return anchor;
        }
        let item = |which: Switch, cx: &mut Context<'_, Self>| {
            let on = which.is_on(mac);
            let agents = which == Switch::Agents;
            let (panel, node) = (cx.entity(), node.clone());
            let label = match (which, on) {
                (Switch::Agents, _) => which.name().to_owned(),
                (_, true) => format!("Turn off {}", which.name()),
                (_, false) => format!("Turn on {}", which.name()),
            };
            DeviceMenuEntry::Row(DeviceMenuRow {
                id: format!("device-menu-{}-{node}", which.id()).into(),
                label: label.into(),
                icon: Some(match which {
                    Switch::Agents => "superhero/agent.svg",
                    _ if on => "superhero/power.svg",
                    Switch::Screen => "superhero/desktop.svg",
                    Switch::Simulators => "superhero/phone.svg",
                }),
                detail: None,
                checkbox: agents,
                checked: agents && on,
                destructive: !agents && on,
                on_select: Box::new(move |_, cx| {
                    panel.update(cx, |panel, cx| {
                        panel.write_switches(&node, which.set(!on), cx);
                    });
                }),
            })
        };
        let mut entries = Vec::new();
        if mac.devices_enabled {
            entries.push(item(Switch::Agents, cx));
            entries.push(DeviceMenuEntry::Separator);
        }
        entries.push(item(Switch::Screen, cx));
        entries.push(item(Switch::Simulators, cx));
        anchor.child(device_dropdown_menu(
            "device-mac-menu",
            &self.tokens,
            entries,
            MenuAnchor::BelowEnd(chrome::BAR_BUTTON_PX),
        ))
    }

    /// What to install on `mac` for one platform, over everything that works without it.
    fn render_need(
        &self,
        palette: &Palette,
        mac: &OrbitFleetNode,
        need: Need,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let name = &mac.name;
        let bar = toolbar(&self.tokens, "Devices toolbar", true)
            .child(self.back_button(cx))
            .child(title(palette, name.clone()).child(status_label(
                palette,
                "device-need-status",
                Tone::Warning,
                need_status(need),
            )))
            .child(chrome::bar_group(&self.tokens).child(self.manage_button(
                "device-need-manage",
                !self.drops_words(),
                cx,
            )));
        let manage = Label {
            id: "device-need-manage-nodes".into(),
            spoken: "Manage device nodes".into(),
            icon: None,
            text: "Manage nodes",
        };
        let (explanation, steps) = match need {
            Need::Xcode => (
                format!(
                    "Orbit set up Simulators on {name}, but Xcode was not found. Only iOS simulators wait for it."
                ),
                [
                    format!("Install Xcode from the Mac App Store on {name}."),
                    "Open Xcode once to accept the license and finish simulator setup.".to_owned(),
                ],
            ),
            Need::AndroidSdk => (
                format!(
                    "Orbit set up Simulators on {name}, but the Android SDK was not found. Only Android \
                     emulators wait for it."
                ),
                [
                    format!(
                        "Install Android Studio on {name}, with the Android SDK and the emulator."
                    ),
                    "Create a virtual device in its Device Manager.".to_owned(),
                ],
            ),
        };
        let checking = self.hub.reading;
        let check = button(
            palette,
            Look::Primary,
            Label {
                id: "device-need-check".into(),
                spoken: "Check again".into(),
                icon: Some(if checking {
                    SPINNER
                } else {
                    "superhero/refresh.svg"
                }),
                text: if checking {
                    "Checking…"
                } else {
                    "Check again"
                },
            },
            &self.tokens,
            checking,
            cx.listener(|panel, _, _, cx| panel.refresh(cx)),
        );
        let guide = v_flex()
            .flex_1()
            .min_w_0()
            .gap(px(8.0))
            .child(
                div()
                    .text_size(px(14.0))
                    .line_height(px(20.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(to_hsla(palette.text))
                    .child(need.title()),
            )
            .child(body(palette).child(explanation))
            .child(
                v_flex()
                    .gap(px(4.0))
                    .children(steps.into_iter().enumerate().map(|(index, step)| {
                        body(palette)
                            .flex()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .w(px(14.0))
                                    .flex_shrink_0()
                                    .child(format!("{}.", index + 1)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_color(to_hsla(palette.text))
                                    .child(step),
                            )
                    })),
            )
            .child(
                h_flex()
                    .flex_wrap()
                    .gap(px(8.0))
                    .pt(px(4.0))
                    .child(check)
                    .child(self.page_button(palette, manage, Page::Manage, cx)),
            );
        let mut sections = Vec::new();
        if let Some(error) = &self.hub.read_error {
            sections.push(self.render_notice(
                palette,
                "device-read-error",
                error.clone(),
                false,
                cx,
            ));
        }
        sections.push(
            Card::new(palette)
                .row(
                    row("device-need", need.title())
                        .items_start()
                        .child(tile(palette, "superhero/warning.svg", Kind::Problem))
                        .child(guide),
                )
                .into_any_element(),
        );
        let mut works = Card::new(palette);
        if mac.remote_control_enabled {
            works = works.row(self.screen_row(palette, mac, cx));
        }
        let other = match need.platform() {
            DevicePlatform::Ios => DevicePlatform::Android,
            DevicePlatform::Android => DevicePlatform::Ios,
        };
        if macs::serves(mac, other) {
            for device in self.device_rows(palette, mac, Some(other), &Search::default(), cx) {
                works = works.row(device);
            }
        }
        if !works.is_empty() {
            let title = format!("Still working on {name}");
            sections.push(section(
                "device-still-working",
                title.clone(),
                section_header(palette, Some(APPLE), title),
                works,
            ));
        }
        self.render_page(bar, page("device-need-page", need.title(), sections))
    }

    /// Every Mac with its switches, on or off, online or not.
    fn render_manage(&self, palette: &Palette, cx: &mut Context<'_, Self>) -> AnyElement {
        let bar = toolbar(&self.tokens, "Devices toolbar", true)
            .child(self.back_button(cx))
            .child(title(palette, "Manage device nodes"));
        let intro = v_flex()
            .w_full()
            .pb(px(8.0))
            .child(section_header(palette, None, "Orbit Mac nodes"))
            .child(page_note(
                palette,
                format!(
                    "Turn on Screen to see and control a Mac, and Simulators to run iOS simulators and Android \
                     emulators on it. Orbit sets everything up; Simulators needs Xcode. {WHO_CAN}"
                ),
            ));
        let mut cards = card_stack();
        if let Some(error) = &self.hub.read_error {
            cards = cards.child(self.render_notice(
                palette,
                "device-read-error",
                error.clone(),
                false,
                cx,
            ));
        }
        for mac in self.hub.macs() {
            cards = cards.child(self.manage_card(palette, mac, cx));
        }
        let nodes = section("device-manage-nodes", "Orbit Mac nodes", intro, cards);
        self.render_page(
            bar,
            page("device-manage-page", "Manage device nodes", vec![nodes]),
        )
    }

    fn manage_card(
        &self,
        palette: &Palette,
        mac: &OrbitFleetNode,
        cx: &mut Context<'_, Self>,
    ) -> impl IntoElement + use<> {
        let name = &mac.name;
        let tools = self.hub.tools(name);
        let (tone, online) = presence(mac);
        let heading = |which: Switch, status: Status| {
            h_flex()
                .items_center()
                .gap(px(8.0))
                .child(row_title(palette, which.name()))
                .when(which.is_on(mac), |el| {
                    let id = format!("device-manage-{}-status-{name}", which.id());
                    el.child(status_label(palette, id, status.tone, status.label))
                })
        };
        let line = |which: Switch| {
            row(format!("device-manage-{}-{name}", which.id()), which.name()).pl(px(TEXT_X_PX))
        };

        let mut card = Card::new(palette).row(
            row(format!("device-manage-{name}"), name.clone())
                .child(tile(palette, APPLE, Kind::Mac))
                .child(copy(palette, name.clone()).child(status_label(
                    palette,
                    format!("device-presence-{name}"),
                    tone,
                    online,
                ))),
        );
        if let Some(status) = self.write_status(palette, mac) {
            card = card.row(status);
        }
        card = card.indented_row(
            TEXT_X_PX,
            line(Switch::Screen)
                .child(
                    div()
                        .flex_1()
                        .child(heading(Switch::Screen, macs::screen_status(mac))),
                )
                .child(self.mac_switch(palette, mac, Switch::Screen, cx)),
        );
        let mut simulators = v_flex().flex_1().min_w_0().child(heading(
            Switch::Simulators,
            macs::simulators_status(mac, tools),
        ));
        if mac.devices_enabled {
            simulators = simulators.child(self.readiness(palette, mac, cx));
        }
        card = card.indented_row(
            TEXT_X_PX,
            line(Switch::Simulators)
                .when(mac.devices_enabled, |el| {
                    el.items_start().py(px(TOP_LINE_PAD_PX))
                })
                .child(simulators)
                .child(self.mac_switch(palette, mac, Switch::Simulators, cx)),
        );
        if mac.devices_enabled {
            let detail =
                format!("Let agent sessions start and control simulators and emulators on {name}.");
            let from = TEXT_X_PX + 24.0;
            card = card.indented_row(
                from,
                line(Switch::Agents)
                    .pl(px(from))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(row_title(palette, Switch::Agents.name()))
                            .child(note(palette, detail)),
                    )
                    .child(self.mac_switch(palette, mac, Switch::Agents, cx)),
            );
        }
        card
    }

    /// What each platform of a Mac with Simulators on has, the tools it runs and how to fix what is missing.
    fn readiness(
        &self,
        palette: &Palette,
        mac: &OrbitFleetNode,
        cx: &mut Context<'_, Self>,
    ) -> Div {
        let platform = |need: Need, reported: Option<DevicePlatformStatus>| {
            use DevicePlatformStatus::{AndroidSdkMissing, Offline, Ready, Starting, XcodeMissing};
            let name = macs::platform_name(need.platform());
            let text = match reported {
                Some(Ready) => format!("{name} ready"),
                Some(XcodeMissing | AndroidSdkMissing) => need.missing().to_owned(),
                Some(Offline) => format!("{name} offline"),
                Some(Starting) | None => format!("{name} starting"),
                Some(_) => format!("{name} not ready"),
            };
            let ok = reported == Some(Ready);
            let icon = if ok {
                "superhero/check.svg"
            } else {
                "superhero/remove.svg"
            };
            let tone = match reported {
                Some(XcodeMissing | AndroidSdkMissing | Offline) => Tone::Warning,
                _ => Tone::Muted,
            };
            let color = to_hsla(palette.tone(tone));
            h_flex()
                .id(gpui_kit::SharedString::from(format!(
                    "device-platform-{name}-{}",
                    mac.name
                )))
                .a11y(
                    gpui_kit::Role::Status,
                    format!("panel.device.platform.{name}.{}", mac.name),
                    text.clone(),
                )
                .items_center()
                .gap(px(4.0))
                .child(superhero_icon(icon, 12.0, color))
                .child(note(palette, text).text_color(color))
                .test_support()
        };
        let versions = self
            .hub
            .tools(&mac.name)
            .map(macs::tool_versions)
            .filter(|versions| !versions.is_empty());
        let needs = macs::needs(mac);
        let alone = needs.len() == 1;
        let fixes: Vec<_> = needs
            .into_iter()
            .map(|need| {
                let name = macs::platform_name(need.platform());
                let label = Label {
                    id: format!("device-how-{name}-{}", mac.name).into(),
                    spoken: format!("How to fix {name} on {}", mac.name).into(),
                    icon: None,
                    text: match need {
                        _ if alone => "How to fix",
                        Need::Xcode => "Fix iOS",
                        Need::AndroidSdk => "Fix Android",
                    },
                };
                let target = Page::Need {
                    node: mac.name.clone(),
                    need,
                };
                self.page_button(palette, label, target, cx)
            })
            .collect();
        v_flex()
            .mt(px(8.0))
            .gap(px(4.0))
            .child(
                h_flex()
                    .flex_wrap()
                    .gap(px(12.0))
                    .child(platform(Need::Xcode, mac.devices.ios))
                    .child(platform(Need::AndroidSdk, mac.devices.android)),
            )
            .children(
                versions.map(|versions| note(palette, versions.join(" · ")).font_family(MONO_FONT)),
            )
            .when(!fixes.is_empty(), |el| {
                el.child(h_flex().mt(px(4.0)).gap(px(8.0)).children(fixes))
            })
    }
}

fn body(palette: &Palette) -> Div {
    div()
        .text_size(px(UI_TEXT_PX))
        .line_height(px(UI_LINE_HEIGHT_PX))
        .text_color(to_hsla(palette.muted))
}

/// What a row of `platform` is, in words a search finds too.
const fn device_kind(platform: DevicePlatform) -> &'static str {
    match platform {
        DevicePlatform::Ios => "iOS simulator",
        DevicePlatform::Android => "Android emulator",
    }
}

const SCREEN_KIND: &str = "Mac desktop";

const fn need_status(need: Need) -> &'static str {
    match need {
        Need::Xcode => "Needs Xcode",
        Need::AndroidSdk => need.missing(),
    }
}
