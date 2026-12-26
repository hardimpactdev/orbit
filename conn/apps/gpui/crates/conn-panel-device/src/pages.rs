//! The Devices pages while no device or screen is open: "Turn on a Mac", the list, Manage and what a platform needs.
//!
//! Each is drawn from the Hub's registry ([`super::macs`]) with the primitives in [`super::layout`]. A Mac's Screen
//! comes first in its section, then its simulators and emulators.

use std::time::{SystemTime, UNIX_EPOCH};

use conn_client::device_hub::{DevicePlatform, RelayDevice};
use conn_orbit::fleet::{DevicePlatformStatus, NodeSwitches, OrbitFleetNode};
use conn_ui::a11y::ConnA11yExt as _;
use conn_ui::chrome::{
    self, ConnTooltipExt as _, UI_LINE_HEIGHT_PX, UI_TEXT_PX, XS_LINE_HEIGHT_PX, XS_TEXT_PX,
};
use conn_ui::color::to_hsla;
use conn_ui::icons::superhero_icon;
use conn_ui::theme::MONO_FONT;
use gpui_kit::TestSupportExt as _;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, Context, Div, FontWeight, MouseButton, SharedString, div, px};

use super::DevicePanel;
use super::fleet::Page;
use super::layout::{
    APPLE, Card, Label, Look, Palette, ROW_GROUP_BUTTON_PX, TEXT_X_PX, button, copy, large_tile,
    note, page, platform_icon, progress_bar, row, row_group, row_title, section, section_header,
    status_label, status_line, switch, tile, title, toolbar,
};
use super::macs::{self, Need, Setup, Status, Tone};
use super::ui::{DeviceMenuEntry, DeviceMenuRow, MenuAnchor, device_dropdown_menu};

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
        (Tone::Muted, format!("Offline · last seen {seen}"))
    }
}

impl DevicePanel {
    /// The page for what the fleet has now.
    pub(super) fn render_pages(&self, cx: &mut Context<'_, Self>) -> AnyElement {
        let palette = Palette::of(&self.tokens);
        let Some(macs) = &self.hub.macs else {
            return self.render_unread(&palette, cx);
        };
        match &self.hub.page {
            Page::Manage if !macs.is_empty() => self.render_manage(&palette, cx),
            Page::Need { node, need } if let Some(mac) = self.hub.mac(node) => {
                self.render_need(&palette, mac, *need, cx)
            }
            _ if macs::is_first_run(macs) => self.render_first_run(&palette, cx),
            _ => self.render_list(&palette, cx),
        }
    }

    /// Before the registry was read. VMs the app already knows stay usable.
    fn render_unread(&self, palette: &Palette, cx: &mut Context<'_, Self>) -> AnyElement {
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
            Card::new(palette).row(row("device-registry", "Devices", true).child(status_line(
                palette,
                "device-registry-status",
                tone,
                icon,
                text.to_owned(),
            )));
        if tone == Tone::Error {
            card = card.row(
                row("device-registry-retry-row", "Try again", true)
                    .child(self.refresh_button(palette, "Retry", cx)),
            );
        }
        let mut sections = vec![card.into_any_element()];
        sections.push(self.render_vm_section(cx));
        self.render_page(
            toolbar(palette, div().child(title(palette, "Devices"))),
            page("device-list", "Device list", false, sections),
        )
    }

    fn render_page(&self, toolbar: Div, page: impl IntoElement) -> AnyElement {
        v_flex()
            .size_full()
            .min_h_0()
            .child(toolbar)
            .child(page)
            .into_any_element()
    }

    fn refresh_button(
        &self,
        palette: &Palette,
        text: &'static str,
        cx: &mut Context<'_, Self>,
    ) -> impl IntoElement {
        button(
            palette,
            Look::Plain,
            Label {
                id: "device-refresh".into(),
                spoken: text.into(),
                icon: Some("superhero/refresh.svg"),
                text,
            },
            &self.tokens,
            self.hub.reading,
            cx.listener(|panel, _, _, cx| panel.refresh(cx)),
        )
    }

    /// Opens `target`.
    fn page_button(
        &self,
        palette: &Palette,
        look: Look,
        label: Label,
        target: Page,
        cx: &mut Context<'_, Self>,
    ) -> impl IntoElement + use<> {
        button(
            palette,
            look,
            label,
            &self.tokens,
            false,
            cx.listener(move |panel, _, _, cx| panel.show_page(target.clone(), cx)),
        )
    }

    fn back_button(
        &self,
        palette: &Palette,
        cx: &mut Context<'_, Self>,
    ) -> impl IntoElement + use<> {
        let label = Label {
            id: "device-back".into(),
            spoken: "Back to devices".into(),
            icon: Some("superhero/chevron-left.svg"),
            text: "Devices",
        };
        self.page_button(palette, Look::Plain, label, Page::List, cx)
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
            row(
                format!("device-switch-row-{}", mac.name),
                format!("{} switches", mac.name),
                true,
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
        row(format!("{id}-row"), "Simulators setup", true).child(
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
    fn render_first_run(&self, palette: &Palette, cx: &mut Context<'_, Self>) -> AnyElement {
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
                row(format!("device-mac-{}", mac.name), mac.name.clone(), false)
                    .flex_wrap()
                    .child(tile(palette, APPLE, Tone::Muted))
                    .child(
                        copy(palette, mac.name.clone())
                            .min_w(px(96.0))
                            .child(presence_label(palette, tone, online)),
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
            .child(large_tile(palette, "superhero/desktop.svg"))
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
        let mut sections = vec![hero.into_any_element()];
        sections.push(self.render_vm_section(cx));
        page("device-list", "Device list", true, sections).into_any_element()
    }

    /// The list: every Mac that is on, the ones that are off, then the VMs.
    fn render_list(&self, palette: &Palette, cx: &mut Context<'_, Self>) -> AnyElement {
        let macs = self.hub.macs();
        let refresh = chrome::icon_button(
            "device-refresh",
            if self.hub.reading {
                SPINNER
            } else {
                "superhero/refresh.svg"
            },
            &self.tokens,
            self.hub.reading,
            cx.listener(|panel, _, _, cx| panel.refresh(cx)),
        )
        .aria_label("Refresh devices")
        .test_support();
        let manage = (!macs.is_empty()).then(|| {
            let label = Label {
                id: "device-manage".into(),
                spoken: "Manage device nodes".into(),
                icon: Some("superhero/settings.svg"),
                text: "Manage",
            };
            self.page_button(palette, Look::Grouped, label, Page::Manage, cx)
        });
        let bar = toolbar(
            palette,
            div().child(title(palette, "Devices")).child(
                chrome::toolbar_group(&self.tokens)
                    .child(refresh)
                    .children(manage),
            ),
        );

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
        for mac in macs.iter().filter(|mac| macs::is_enabled(mac)) {
            sections.push(self.render_mac(palette, mac, cx));
        }
        let mut off = Card::dashed(palette);
        for mac in macs.iter().filter(|mac| !macs::is_enabled(mac)) {
            let (_, online) = presence(mac);
            let label = Label {
                id: format!("device-enable-{}", mac.name).into(),
                spoken: format!("Enable {}", mac.name).into(),
                icon: None,
                text: "Enable",
            };
            let name = format!("Turn on {}", mac.name);
            off = off.row(
                row(format!("device-mac-{}", mac.name), name.clone(), false)
                    .child(tile(palette, APPLE, Tone::Muted))
                    .child(copy(palette, name).child(note(palette, online).truncate()))
                    .child(self.page_button(palette, Look::Plain, label, Page::Manage, cx)),
            );
        }
        if !off.is_empty() {
            sections.push(off.into_any_element());
        }
        if macs.is_empty() {
            let text = "No Macs in your Orbit fleet. Add one in Orbit to use its screen and simulators here.";
            sections.push(
                Card::new(palette)
                    .row(
                        row("device-empty", text, false)
                            .child(tile(palette, APPLE, Tone::Muted))
                            .child(note(palette, text).flex_1().min_w_0()),
                    )
                    .into_any_element(),
            );
        }
        sections.push(self.render_vm_section(cx));
        self.render_page(bar, page("device-list", "Device list", false, sections))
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
                row(format!("{id}-row"), "Notice", true)
                    .child(div().flex_1().min_w_0().child(line))
                    .when(dismiss, |el| {
                        el.child(
                            chrome::icon_button(
                                "device-notice-dismiss",
                                "superhero/close.svg",
                                &self.tokens,
                                false,
                                cx.listener(|panel, _, _, cx| panel.dismiss_notice(cx)),
                            )
                            .aria_label("Dismiss"),
                        )
                    }),
            )
            .into_any_element()
    }

    /// One Mac that is on: its status and menu over what it serves, still needs or is doing.
    fn render_mac(
        &self,
        palette: &Palette,
        mac: &OrbitFleetNode,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let name = &mac.name;
        let tools = self.hub.tools(name);
        let status = macs::mac_status(mac, tools);
        let current = self.hub.fleet.current_node.as_deref() == Some(name);
        let header = section_header(palette, Some(APPLE), name.clone())
            .when(current, |el| el.child(note(palette, "this thread")))
            .child(status_label(
                palette,
                format!("device-status-{name}"),
                status,
                status.tone == Tone::Success,
            ))
            .child(div().flex_1())
            .child(self.render_mac_menu(mac, cx));

        let mut card = Card::new(palette);
        if let Some(status) = self.write_status(palette, mac) {
            card = card.row(status);
        }
        if mac.online {
            for need in macs::needs(mac) {
                card = card.row(self.need_row(palette, mac, need, cx));
            }
            if mac.remote_control_enabled {
                card = card.row(self.screen_row(palette, mac, cx));
            }
            if let Some(setup) = macs::setup(mac, tools) {
                card = card.row(self.setup_row(palette, mac, &setup));
            }
            for device in self.device_rows(palette, mac, None, cx) {
                card = card.row(device);
            }
        } else {
            let seen = format!("Last seen {}", macs::last_seen(mac, now_ms()));
            card = card.row(
                row(format!("device-offline-{name}"), seen.clone(), false)
                    .child(tile(palette, "superhero/unplug.svg", Tone::Muted))
                    .child(copy(palette, seen).child(note(palette, macs::resumes(mac)))),
            );
        }
        section(format!("device-mac-{name}"), name.clone(), header, card)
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
        let label = Label {
            id: format!("device-fix-{platform}-{}", mac.name).into(),
            spoken: format!("Fix {platform} on {}", mac.name).into(),
            icon: None,
            text: "Fix",
        };
        let target = Page::Need {
            node: mac.name.clone(),
            need,
        };
        row(
            format!("device-need-{platform}-{}", mac.name),
            need.title(),
            false,
        )
        .child(tile(palette, "superhero/warning.svg", Tone::Warning))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(row_title(palette, need.title()))
                .child(note(palette, detail)),
        )
        .child(self.page_button(palette, Look::Plain, label, target, cx))
    }

    /// The Mac's own desktop, opened in the Remote Control view.
    fn screen_row(
        &self,
        palette: &Palette,
        mac: &OrbitFleetNode,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let status = macs::screen_status(mac);
        if status.tone == Tone::Warning {
            let detail = format!(
                "Allow Screen Recording and Accessibility for Orbit on {}.",
                mac.name
            );
            return row(
                format!("device-screen-{}", mac.name),
                "Screen needs permission",
                false,
            )
            .child(tile(palette, "superhero/warning.svg", Tone::Warning))
            .child(copy(palette, "Screen needs permission").child(note(palette, detail)))
            .into_any_element();
        }
        let key = format!("node:{}", mac.name);
        let local = self.hub.is_local(&mac.name);
        let state = if local { "This Mac" } else { status.label };
        let open = self.has_screen(&key).then(|| {
            button(
                palette,
                Look::Plain,
                Label {
                    id: format!("vm-row-{key}").into(),
                    spoken: format!("Open {} screen", mac.name).into(),
                    icon: Some("superhero/arrow-up-right.svg"),
                    text: "Open",
                },
                &self.tokens,
                false,
                cx.listener(move |panel, _, window, cx| panel.open_screen(&key, window, cx)),
            )
        });
        row(
            format!("device-screen-{}", mac.name),
            format!("Screen, {state}"),
            false,
        )
        .child(tile(palette, "superhero/desktop.svg", Tone::Muted))
        .child(
            copy(palette, "Screen")
                .child(note(palette, format!("Mac desktop · {state}")).truncate()),
        )
        .children(open)
        .into_any_element()
    }

    /// The Mac's simulators and emulators, running ones first; `only` keeps one platform.
    fn device_rows(
        &self,
        palette: &Palette,
        mac: &OrbitFleetNode,
        only: Option<DevicePlatform>,
        cx: &mut Context<'_, Self>,
    ) -> Vec<AnyElement> {
        let name = &mac.name;
        if !macs::serves_any(mac) {
            return Vec::new();
        }
        let line = |tone: Tone, icon: &'static str, text: String| {
            let id = format!("device-inventory-{name}");
            row(format!("{id}-row"), "Simulators", true)
                .child(status_line(palette, id, tone, icon, text))
        };
        let inventory = self.hub.inventories.get(name);
        let mut rows = Vec::new();
        if let Some(error) = inventory.and_then(|inventory| inventory.error.clone()) {
            let icon = "superhero/error-circle.svg";
            rows.push(line(Tone::Error, icon, error).into_any_element());
        }
        let Some(devices) = inventory.and_then(|inventory| inventory.devices.as_ref()) else {
            if rows.is_empty() {
                let text = "Finding devices…".to_owned();
                rows.push(line(Tone::Muted, SPINNER, text).into_any_element());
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
        if devices.is_empty() && rows.is_empty() {
            let text = "No simulators or emulators yet. Create one on the Mac, then refresh.";
            rows.push(line(Tone::Muted, "superhero/phone.svg", text.to_owned()).into_any_element());
        }
        rows.extend(
            devices
                .into_iter()
                .map(|device| self.device_row(palette, name, device, cx)),
        );
        rows
    }

    fn device_row(
        &self,
        palette: &Palette,
        node: &str,
        device: &RelayDevice,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let kind = match device.platform {
            DevicePlatform::Ios => "Simulator",
            DevicePlatform::Android => "Emulator",
        };
        let state = if device.running { "Running" } else { "Stopped" };
        let (text, icon) = if device.running {
            ("Open", "superhero/arrow-up-right.svg")
        } else {
            ("Start", "superhero/play.svg")
        };
        let id = format!("{node}-{}", device.id);
        let stopping = self
            .hub
            .stopping
            .contains(&(node.to_owned(), device.id.clone()));
        let state = if stopping { "Powering off…" } else { state };
        let open = {
            let (node, device) = (node.to_owned(), device.clone());
            let look = if device.running {
                Look::Joined
            } else {
                Look::Plain
            };
            button(
                palette,
                look,
                Label {
                    id: format!("device-open-{id}").into(),
                    spoken: format!("{text} {} on {node}", device.name).into(),
                    icon: Some(icon),
                    text,
                },
                &self.tokens,
                stopping,
                cx.listener(move |panel, _, _, cx| panel.select_device(&node, device.clone(), cx)),
            )
        };
        let actions = if device.running {
            let label = format!("Power off {} on {node}", device.name);
            let (node, device) = (node.to_owned(), device.clone());
            let off = chrome::icon_button(
                SharedString::from(format!("device-power-off-{id}")),
                "superhero/power.svg",
                &self.tokens,
                stopping,
                cx.listener(move |panel, _, _, cx| panel.power_off(&node, &device, cx)),
            )
            .size(px(ROW_GROUP_BUTTON_PX))
            .aria_label(label)
            .conn_tooltip("Power off device", &self.tokens)
            .test_support();
            row_group(palette).child(off).child(open).into_any_element()
        } else {
            open
        };
        row(
            format!("device-row-{id}"),
            format!("{}, {kind}, {state}", device.name),
            false,
        )
        .child(tile(palette, platform_icon(device.platform), Tone::Muted))
        .child(
            copy(palette, device.name.clone())
                .child(note(palette, format!("{kind} · {state}")).truncate()),
        )
        .child(actions)
        .into_any_element()
    }

    /// A Mac's ⋯ menu: agents as a checkmark, then each switch.
    fn render_mac_menu(&self, mac: &OrbitFleetNode, cx: &mut Context<'_, Self>) -> Div {
        let node = mac.name.clone();
        let open = self.hub.menu.as_ref() == Some(&node);
        let toggle = node.clone();
        let trigger = chrome::icon_button(
            SharedString::from(format!("device-menu-{node}")),
            "superhero/more-horizontal.svg",
            &self.tokens,
            false,
            cx.listener(move |panel, _, _, cx| panel.toggle_mac_menu(&toggle, cx)),
        )
        .aria_label(format!("{node} actions"))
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
            MenuAnchor::BelowEnd(24.0),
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
        let manage = |id: &'static str,
                      text: &'static str,
                      icon: Option<&'static str>,
                      cx: &mut Context<'_, Self>| {
            let label = Label {
                id: id.into(),
                spoken: "Manage device nodes".into(),
                icon,
                text,
            };
            self.page_button(palette, Look::Plain, label, Page::Manage, cx)
        };
        let status = Status {
            tone: Tone::Warning,
            label: match need {
                Need::Xcode => "Needs Xcode",
                Need::AndroidSdk => need.missing(),
            },
        };
        let bar = toolbar(
            palette,
            div()
                .child(self.back_button(palette, cx))
                .child(title(palette, name.clone()).child(status_label(
                    palette,
                    "device-need-status",
                    status,
                    false,
                )))
                .child(manage(
                    "device-need-manage",
                    "Manage",
                    Some("superhero/settings.svg"),
                    cx,
                )),
        );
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
                    .child(manage("device-need-manage-nodes", "Manage nodes", None, cx)),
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
                    row("device-need", need.title(), false)
                        .items_start()
                        .child(tile(palette, "superhero/warning.svg", Tone::Warning))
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
            for device in self.device_rows(palette, mac, Some(other), cx) {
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
        self.render_page(bar, page("device-need-page", need.title(), false, sections))
    }

    /// Every Mac with its switches, on or off, online or not.
    fn render_manage(&self, palette: &Palette, cx: &mut Context<'_, Self>) -> AnyElement {
        let bar = toolbar(
            palette,
            div()
                .child(self.back_button(palette, cx))
                .child(title(palette, "Manage device nodes")),
        );
        let intro = v_flex()
            .w_full()
            .gap(px(4.0))
            .child(section_header(palette, None, "Orbit Mac nodes"))
            .child(note(
                palette,
                format!(
                    "Turn on Screen to see and control a Mac, and Simulators to run iOS simulators and Android \
                     emulators on it. Orbit sets everything up; Simulators needs Xcode. {WHO_CAN}"
                ),
            ));
        let mut cards = v_flex().w_full().gap(px(8.0));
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
            page(
                "device-manage-page",
                "Manage device nodes",
                false,
                vec![nodes],
            ),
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
                    el.child(status_label(palette, id, status, false))
                })
        };
        let line = |which: Switch, compact: bool| {
            row(
                format!("device-manage-{}-{name}", which.id()),
                which.name(),
                compact,
            )
            .pl(px(TEXT_X_PX))
        };

        let mut card = Card::new(palette).row(
            row(format!("device-manage-{name}"), name.clone(), false)
                .child(tile(palette, APPLE, Tone::Muted))
                .child(copy(palette, name.clone()).child(presence_label(palette, tone, online))),
        );
        if let Some(status) = self.write_status(palette, mac) {
            card = card.row(status);
        }
        card = card.indented_row(
            TEXT_X_PX,
            line(Switch::Screen, true)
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
            line(Switch::Simulators, true)
                .when(mac.devices_enabled, |el| el.items_start())
                .child(simulators)
                .child(self.mac_switch(palette, mac, Switch::Simulators, cx)),
        );
        if mac.devices_enabled {
            let detail =
                format!("Let agent sessions start and control simulators and emulators on {name}.");
            let from = TEXT_X_PX + 24.0;
            card = card.indented_row(
                from,
                line(Switch::Agents, false)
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
            let (icon, tone) = if ok {
                ("superhero/check.svg", Tone::Success)
            } else {
                ("superhero/remove.svg", Tone::Muted)
            };
            h_flex()
                .id(SharedString::from(format!(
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
                .child(superhero_icon(icon, 12.0, to_hsla(palette.tone(tone))))
                .child(note(palette, text))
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
                self.page_button(palette, Look::Plain, label, target, cx)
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

fn presence_label(palette: &Palette, tone: Tone, text: String) -> Div {
    let color = to_hsla(palette.tone(tone));
    h_flex()
        .items_center()
        .gap(px(6.0))
        .text_size(px(XS_TEXT_PX))
        .line_height(px(XS_LINE_HEIGHT_PX))
        .text_color(color)
        .child(div().flex_shrink_0().size(px(6.0)).rounded_full().bg(color))
        .child(div().min_w_0().truncate().child(text))
}
