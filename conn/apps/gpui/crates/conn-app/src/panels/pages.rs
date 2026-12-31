//! Makes the pages panels show. A thread's right panel ([`super::RightPanel`]) and a window of its
//! own ([`super::window::PanelWindow`]) make theirs here, each with its own context, and share what
//! stands in a page's place and what a page may ask of the Mac outside any thread.

use std::sync::Arc;

use conn_client::Connection;
use conn_state::{AnnotationRecord, RightPanelTab};
use conn_theme::Tokens;
use gpui_kit::TestSupportExt as _;
use gpui_kit::component::h_flex;
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, Entity, FocusHandle, SharedString, Window, div};

use super::addons::{self, PanelAddon};
use super::browser::{BrowserPanel, Navigation};
use super::color::to_hsla;
use super::device::{DeviceFleet, DevicePanel, DeviceView};
use super::web_host_bridge::HostPanelAction;
use super::web_panel::{WebPanelConfig, WebPanelContext, WebPanelHost};
use super::{annotations, chrome, open_external};
use crate::a11y::ConnA11yExt as _;
use crate::shell::CardClip;

/// The page of the registered web panel `addon`.
#[expect(
    clippy::too_many_arguments,
    reason = "everything a web panel's page is made of"
)]
pub(super) fn web_page(
    addon: &PanelAddon,
    tokens: Tokens,
    context: WebPanelContext,
    connection: Option<Connection>,
    orbit_tasks: Arc<crate::orbit_tasks::OrbitTasksRuntime>,
    card_clip: CardClip,
    window: &mut Window,
    cx: &mut App,
) -> Entity<WebPanelHost> {
    let config = WebPanelConfig::for_addon(addon);
    cx.new(|cx| {
        WebPanelHost::new_with_host_runtime(
            config,
            tokens,
            context,
            connection,
            Some(orbit_tasks),
            card_clip,
            window,
            cx,
        )
    })
}

/// What the Browser and Device panels show of a project's annotations.
pub(super) type Annotations = (
    Vec<AnnotationRecord>,
    conn_state::ClaimerTitles,
    bool,
    annotations::MoveTargets,
);

/// What a browser tab starts with. Without a thread all but `first` is absent.
#[derive(Default)]
pub(super) struct BrowserStart {
    pub(super) host_handle: Option<Arc<crate::preview_host::BrowserHandle>>,
    pub(super) project: Option<String>,
    pub(super) workspace_root: Option<String>,
    pub(super) environment: Option<String>,
    /// The history's project key and host.
    pub(super) history: (Option<String>, Option<String>),
    pub(super) annotations: Option<Annotations>,
    /// The address it loads, and how it counts.
    pub(super) first: Option<(String, Navigation)>,
}

/// A browser tab's page. Subscribe to it before [`start_browser`], which can already change it.
pub(super) fn browser_page(
    tokens: Tokens,
    card_clip: CardClip,
    window: &mut Window,
    cx: &mut App,
) -> Entity<BrowserPanel> {
    cx.new(|cx| BrowserPanel::new(tokens, card_clip, window, cx))
}

pub(super) fn start_browser(browser: &Entity<BrowserPanel>, start: BrowserStart, cx: &mut App) {
    browser.update(cx, |b, cx| {
        if let Some(handle) = start.host_handle {
            b.set_host_handle(handle);
        }
        b.set_project(start.project, cx);
        b.set_workspace_root(start.workspace_root, cx);
        if let Some(environment) = start.environment {
            b.set_environment(environment, cx);
        }
        // Before the first address: opening it records the visit under the project.
        b.set_history_context(start.history.0, start.history.1, cx);
        if let Some((records, claimers, ready, moves)) = start.annotations {
            b.sync_annotations(records, claimers, ready, moves, cx);
        }
        match start.first {
            Some((url, Navigation::User)) => b.navigate(url, cx),
            Some((url, Navigation::Restore)) => b.restore(url, cx),
            None => {}
        }
    });
}

/// The Devices page. Subscribe to it before [`start_device`].
pub(super) fn device_page(
    tokens: Tokens,
    card_clip: CardClip,
    window: &mut Window,
    cx: &mut App,
) -> Entity<DevicePanel> {
    cx.new(|cx| DevicePanel::new(tokens, card_clip, window, cx))
}

pub(super) fn start_device(
    device: &Entity<DevicePanel>,
    fleet: DeviceFleet,
    annotations: Option<Annotations>,
    view: DeviceView,
    cx: &mut App,
) {
    device.update(cx, |p, cx| {
        p.set_fleet(fleet, cx);
        if let Some((records, claimers, ready, moves)) = annotations {
            p.sync_annotations(records, claimers, ready, moves, cx);
        }
        p.set_view(view, cx);
    });
}

/// Does what a page asks of the Mac itself. Whether `action` was such a request.
pub(super) fn act_outside(action: &HostPanelAction) -> bool {
    match action {
        HostPanelAction::OpenIssue { url, .. } | HostPanelAction::OpenExternal { url } => {
            open_external(url);
        }
        HostPanelAction::ConnectGitHub => {
            if !conn_ui::in_test() {
                conn_ui::RT.spawn(async move {
                    if let Ok(client) = conn_desktop::orbit::OrbitPullRequestsClient::live()
                        && let Ok(started) = client.start_github_oauth().await
                    {
                        open_external(&started.authorize_url);
                    }
                });
            }
        }
        _ => return false,
    }
    true
}

/// What a web panel's place says when this Mac has no such panel.
#[must_use]
pub(super) fn missing_addon(id: &str) -> String {
    if id == addons::MISSION_CONTROL_ADDON_ID {
        super::MISSION_CONTROL_MISSING.to_owned()
    } else {
        format!("Add-on panel \"{id}\" is not installed.")
    }
}

/// What a web panel's place shows without a page: why the profile left it without one
/// (not loaded yet, not registered, a configuration error, turned off), else `missing`. A
/// place that awaits its registration offers a Retry that reads the profile again.
pub(super) fn missing_addon_state(
    id: &str,
    missing: String,
    addons: &[PanelAddon],
    retry_focus: &FocusHandle,
    card_clip: &CardClip,
    tokens: &Tokens,
    on_retry: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let addon = addons.iter().find(|addon| addon.manifest.id == id);
    let reason = addon.and_then(PanelAddon::unavailable_reason);
    let message: SharedString = reason.unwrap_or(missing).into();
    if addon.is_some_and(PanelAddon::awaits_registration) {
        let name = addon.map_or(id, |addon| addon.manifest.name.as_str());
        return div()
            .relative()
            .size_full()
            .child(conn_panel_browser::load_error_view::render_load_error(
                conn_panel_browser::load_error_view::LoadErrorIds {
                    view: format!("panel.unavailable.{id}").into(),
                    view_ax: format!("panel.unavailable.{id}").into(),
                    view_label: format!("{name} is unavailable").into(),
                    retry: format!("panel-unavailable-retry-{id}").into(),
                    retry_ax: format!("panel.unavailable.{id}.retry").into(),
                },
                conn_panel_browser::load_error_view::LoadErrorText {
                    message: message.to_string(),
                    detail: "Waiting for the Hub panel registry".to_owned(),
                    address: None,
                },
                retry_focus,
                card_clip,
                tokens,
                on_retry,
            ))
            .into_any_element();
    }
    div()
        .id(SharedString::from(format!("panel.unavailable.{id}")))
        .a11y_group(format!("panel.unavailable.{id}"), message.clone())
        .size_full()
        .child(chrome::empty_state(tokens, message))
        .into_any_element()
}

/// The strip above Mission Control that says why a pull request did not open. The page below
/// stays on what it showed.
pub(super) fn pull_request_failure(
    message: String,
    tokens: &Tokens,
    on_retry: Option<impl Fn(&mut Window, &mut App) + 'static>,
    on_dismiss: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let fg = to_hsla(tokens.foreground);
    let muted = to_hsla(tokens.muted_foreground);
    let border = to_hsla(tokens.shell_divider);
    let button = |id: &'static str, ax: &'static str, label: &'static str, color| {
        div()
            .id(id)
            .test_support()
            .a11y_button(ax, label)
            .flex_shrink_0()
            .px_2()
            .cursor_pointer()
            .text_color(color)
            .child(label)
    };
    h_flex()
        .id("pull-request-failure")
        .test_support()
        .a11y_group("panel.pull-request-failure", message.clone())
        .w_full()
        .flex_shrink_0()
        .items_center()
        .gap_2()
        .px_3()
        .py_1()
        .border_b_1()
        .border_color(border)
        .child(div().flex_1().min_w_0().text_color(fg).child(message))
        .children(on_retry.map(|on_retry| {
            button(
                "pull-request-failure-retry",
                "panel.pull-request-failure.retry",
                "Retry",
                fg,
            )
            .on_click(move |_, window, cx| on_retry(window, cx))
        }))
        .child(
            button(
                "pull-request-failure-dismiss",
                "panel.pull-request-failure.dismiss",
                "Dismiss",
                muted,
            )
            .on_click(move |_, window, cx| on_dismiss(window, cx)),
        )
        .into_any_element()
}

/// The name of a panel of `kind` in a window of its own: the six the design names, else the
/// name the web panel is registered under.
#[must_use]
pub(crate) fn window_panel_name(kind: &RightPanelTab, addons: &[PanelAddon]) -> String {
    match kind {
        RightPanelTab::Device => "Devices".to_owned(),
        RightPanelTab::Addon(id) if id == addons::MISSION_CONTROL_ADDON_ID => {
            "Mission Control".to_owned()
        }
        RightPanelTab::Addon(id) if id == addons::MCP_ADDON_ID => "MCP".to_owned(),
        RightPanelTab::Addon(id) if id == addons::API_CLIENT_ADDON_ID => "API".to_owned(),
        _ => super::header::panel_tab_label(kind, addons).to_owned(),
    }
}
