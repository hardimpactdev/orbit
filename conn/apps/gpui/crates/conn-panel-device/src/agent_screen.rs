//! An agent's request for one Mac's screen in the thread it works in, and what came of it.
//!
//! It opens the row a person would click, by its exact name, without taking the keyboard. Only that Mac answers it: a
//! row that is missing, ambiguous or not ready fails the request with the reason, and nothing else is opened instead.

use std::time::Duration;

use conn_state::PanelOwner;
use gpui_kit::{Context, Task};

use super::DevicePanel;
use super::macs;
use super::vm_session::TargetKey;
use super::vm_stream::VmStatus;

/// How long a request waits for the first frame. The server gives the desktop 15 s, relay included.
pub const HOST_SCREEN_WAIT: Duration = Duration::from_secs(10);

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

struct HostRequest {
    owner: PanelOwner,
    node: String,
    key: TargetKey,
    opened: bool,
}

impl DevicePanel {
    /// Opens the screen of the Mac listed as exactly `node` for `owner`, whose thread the panel shows. Answers at its
    /// first frame, when it fails, or after [`HOST_SCREEN_WAIT`].
    pub fn open_host_screen(
        &mut self,
        owner: &PanelOwner,
        node: &str,
        cx: &mut Context<'_, Self>,
    ) -> Task<HostScreen> {
        if self.hub.macs.is_none() && !self.hub.reading {
            self.read_macs(cx);
        }
        let mut request = HostRequest {
            owner: owner.clone(),
            node: node.to_owned(),
            key: format!("node:{node}"),
            opened: false,
        };
        if let Some(done) = self.advance_host_request(&mut request, false, cx) {
            return Task::ready(done);
        }
        // Every change a request waits for notifies the panel: the registry, the session and the paint of a frame.
        let (changed, mut changes) = tokio::sync::mpsc::channel(1);
        let watch = cx.observe_self(move |_, _| {
            let _ = changed.try_send(());
        });
        let mut deadline = cx.background_executor().timer(HOST_SCREEN_WAIT);
        cx.spawn(async move |this, cx| {
            let _watch = watch;
            loop {
                let timed_out = tokio::select! {
                    _ = changes.recv() => false,
                    () = &mut deadline => true,
                };
                match this.update(cx, |panel, cx| {
                    panel.advance_host_request(&mut request, timed_out, cx)
                }) {
                    Ok(Some(done)) => return done,
                    Ok(None) => {}
                    Err(_) => return HostScreen::Failed("Conn window closed.".to_owned()),
                }
            }
        })
    }

    /// Opens the screen once its row is ready and says how it stands. `None` while there is something to wait for.
    fn advance_host_request(
        &mut self,
        request: &mut HostRequest,
        timed_out: bool,
        cx: &mut Context<'_, Self>,
    ) -> Option<HostScreen> {
        let node = &request.node;
        let left = || {
            let why = format!("The user left {node}'s screen before it showed a picture.");
            Some(HostScreen::Failed(why))
        };
        if self.screen_owner() != Some(&request.owner) || !self.screen_visible {
            return left();
        }
        if let Err(why) = self.host_screen_ready(node) {
            // A read on its way may know better.
            return (timed_out || !self.hub.reading).then_some(HostScreen::Failed(why));
        }
        if !request.opened {
            request.opened = true;
            self.vm_open_unfocused(&request.key, cx);
        }
        let Some(session) = self
            .vm
            .selected_session()
            .filter(|session| session.target.key() == request.key)
        else {
            return left();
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

fn needs_permission(node: &str) -> String {
    format!("Orbit on {node} needs the Screen Recording and Accessibility permissions.")
}
