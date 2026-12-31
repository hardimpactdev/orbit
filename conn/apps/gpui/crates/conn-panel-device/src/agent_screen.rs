//! An agent's request for one Mac's screen in the thread it works in, and what came of it.
//!
//! It opens the row a person would click, by its exact name, without taking the keyboard. Only that Mac answers it. The
//! shell takes three steps, so that no other device ever shows or connects on the way:
//!
//! 1. [`DevicePanel::await_host_row`] finds the row. Until then the panel stays as it is, and a row that is missing,
//!    ambiguous or not ready ends the request there;
//! 2. [`DevicePanel::select_host_screen`] puts the Mac in the place of whatever the thread had open;
//! 3. the shell shows Devices, and [`DevicePanel::await_host_screen`] says what came.

use std::time::Duration;

use conn_state::PanelOwner;
use gpui_kit::{Context, Task};

use super::DevicePanel;
use super::macs;
use super::vm_session::TargetKey;
use super::vm_stream::VmStatus;

/// How long a request waits for the Hub's registry when the last read has no ready row.
const HOST_ROW_WAIT: Duration = Duration::from_secs(2);
/// How long a request waits for the first frame. With [`HOST_ROW_WAIT`] and the relay it stays within the 15 s the
/// server gives the desktop.
pub const HOST_SCREEN_WAIT: Duration = Duration::from_secs(10);

const CLOSED: &str = "Conn window closed.";

/// Where a requested screen stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostScreen {
    /// The connection goes on without a frame yet.
    Connecting,
    /// A frame is on display.
    Live,
    /// Why there is no screen, without addresses or other session details.
    Failed(String),
}

fn left(node: &str) -> String {
    format!("The user left {node}'s screen before it showed a picture.")
}

impl DevicePanel {
    /// Answers once Devices offers the screen of exactly one Mac named `node`, or why it does not. Shows and connects
    /// nothing.
    pub fn await_host_row(
        &mut self,
        node: &str,
        cx: &mut Context<'_, Self>,
    ) -> Task<Result<(), String>> {
        if self.host_screen_ready(node).is_err() && !self.hub.reading {
            // The last read can be old while the panel is hidden.
            self.read_macs(cx);
        }
        let node = node.to_owned();
        let closed = Err(CLOSED.to_owned());
        self.wait_until(HOST_ROW_WAIT, closed, cx, move |panel, timed_out| {
            let ready = panel.host_screen_ready(&node);
            (ready.is_ok() || timed_out || !panel.hub.reading).then_some(ready)
        })
    }

    /// Puts the screen of `node` in the place of what `owner`'s thread had open: another Mac parks, and a simulator or
    /// emulator runs on but its streams end. Changes nothing when it fails.
    pub fn select_host_screen(
        &mut self,
        owner: &PanelOwner,
        node: &str,
        cx: &mut Context<'_, Self>,
    ) -> Result<(), String> {
        if self.screen_owner() != Some(owner) {
            return Err(left(node));
        }
        self.host_screen_ready(node)?;
        if self.open_device().is_some() || self.starting_device().is_some() {
            self.return_to_list(cx);
        }
        self.vm_open_unfocused(&host_key(node), cx);
        Ok(())
    }

    /// Answers at the first frame of the selected screen of `node`, when it fails, or after [`HOST_SCREEN_WAIT`].
    pub fn await_host_screen(
        &mut self,
        owner: &PanelOwner,
        node: &str,
        cx: &mut Context<'_, Self>,
    ) -> Task<HostScreen> {
        if !self.screen_visible {
            // It did not come to be shown, and must not connect whenever Devices is opened next.
            self.vm.asked = None;
        }
        let (owner, node) = (owner.clone(), node.to_owned());
        let closed = HostScreen::Failed(CLOSED.to_owned());
        self.wait_until(HOST_SCREEN_WAIT, closed, cx, move |panel, timed_out| {
            panel.host_screen(&owner, &node, timed_out)
        })
    }

    /// Asks `check` now, at every change of the panel and once more after `limit`, until it has an answer. The registry,
    /// the sessions and the paint of a frame all notify the panel.
    fn wait_until<T: 'static>(
        &mut self,
        limit: Duration,
        closed: T,
        cx: &mut Context<'_, Self>,
        check: impl Fn(&Self, bool) -> Option<T> + 'static,
    ) -> Task<T> {
        if let Some(answer) = check(self, false) {
            return Task::ready(answer);
        }
        let (changed, mut changes) = tokio::sync::mpsc::channel(1);
        let watch = cx.observe_self(move |_, _| {
            let _ = changed.try_send(());
        });
        let mut deadline = cx.background_executor().timer(limit);
        cx.spawn(async move |this, cx| {
            let _watch = watch;
            loop {
                let timed_out = tokio::select! {
                    _ = changes.recv() => false,
                    () = &mut deadline => true,
                };
                match this.read_with(cx, |panel, _| check(panel, timed_out)) {
                    Ok(Some(answer)) => return answer,
                    Ok(None) if !timed_out => {}
                    _ => return closed,
                }
            }
        })
    }

    /// How the selected screen of `node` stands. `None` while there is something to wait for.
    fn host_screen(&self, owner: &PanelOwner, node: &str, timed_out: bool) -> Option<HostScreen> {
        if self.screen_owner() != Some(owner) || !self.screen_visible {
            return Some(HostScreen::Failed(left(node)));
        }
        if let Err(why) = self.host_screen_ready(node) {
            return Some(HostScreen::Failed(why));
        }
        let key = host_key(node);
        let Some(session) = self
            .vm
            .selected_session()
            .filter(|session| session.target.key() == key)
        else {
            return Some(HostScreen::Failed(left(node)));
        };
        let records = session.hello.is_none_or(|hello| hello.tcc.screen_capture);
        match &session.status {
            VmStatus::Disconnected(why) => Some(HostScreen::Failed(format!(
                "Conn could not show {node}'s screen: {why}."
            ))),
            VmStatus::TccRequired(_) if !records => {
                Some(HostScreen::Failed(needs_permission(node)))
            }
            // Set by the paint of a frame of this connection alone.
            VmStatus::Connected | VmStatus::TccRequired(_) if session.frame_epoch.is_some() => {
                Some(HostScreen::Live)
            }
            _ => timed_out.then_some(HostScreen::Connecting),
        }
    }

    /// Whether Devices offers the screen of exactly one Mac named `node`, or why not.
    fn host_screen_ready(&self, node: &str) -> Result<(), String> {
        let hub = &self.hub;
        if hub.fleet.hub.is_none() {
            return Err("Conn is not connected to Orbit, so Devices lists no Macs.".to_owned());
        }
        let Some(macs) = &hub.macs else {
            return Err(hub.read_error.clone().unwrap_or_else(|| {
                "Conn has not read the Macs from the Hub yet. Try again in a moment.".to_owned()
            }));
        };
        let mut named = macs.iter().filter(|mac| mac.name == node);
        let Some(mac) = named.next() else {
            return Err(format!("Devices lists no Mac named {node}."));
        };
        if named.next().is_some() {
            return Err(format!("Devices lists more than one Mac named {node}."));
        }
        if hub.is_local(node) {
            return Err(format!(
                "Conn runs on {node} itself, so it cannot show that Mac's screen."
            ));
        }
        if !mac.remote_control_enabled {
            return Err(format!("Screen is off for {node} in Devices."));
        }
        if !mac.online {
            return Err(format!("{node} is offline."));
        }
        if macs::needs_permission(mac) {
            return Err(needs_permission(node));
        }
        if !macs::screen_ready(mac) {
            return Err(format!(
                "{node} is still starting Remote Control. Try again in a moment."
            ));
        }
        Ok(())
    }
}

fn host_key(node: &str) -> TargetKey {
    format!("node:{node}")
}

fn needs_permission(node: &str) -> String {
    format!("Orbit on {node} needs the Screen Recording and Accessibility permissions.")
}
