//! Panel requests to connected desktops. A thread's panels fan out and the first success answers
//! the agent. Tabs and windows with an id of their own are one Mac's: a new window opens on one
//! named Mac, a request with an id is answered by the Mac that has it, and a list takes every Mac.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use conn_contract::{
    AgentPanelRequest, AgentPanelResponse, AgentPanelSubscribeInput,
    source::{
        DesktopPanelRequest, DesktopPanelResponse, DesktopPanelSubscription, FilesAction,
        PanelGroupAction, PanelGroupAnswer, PanelRequestFrame, PanelResponseFrame,
        PanelSubscriptionFrame,
    },
};
use conn_engine::BoxFuture;
use conn_mcp::{MacPanels, OpenPanels, PanelGroupReply, PanelPortError, PanelsPort, SilentMac};
use tokio::{
    sync::{mpsc, oneshot},
    time::Instant,
};

/// Limits open desktop streams, queued requests per desktop, and simultaneous tool waits.
const MAX_DESKTOPS: usize = 16;
const MAX_PENDING: usize = 64;
const QUEUE_CAPACITY: usize = 16;
/// How long a list waits for the other Macs once one has answered.
const LIST_GRACE: Duration = Duration::from_secs(2);

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct PanelError {
    pub reason: &'static str,
    pub message: String,
}

#[derive(Debug)]
enum Pending {
    First(Box<FirstSuccess>),
    EachMac(EachMac),
}

/// A request that any desktop may answer.
#[derive(Debug)]
struct FirstSuccess {
    remaining: usize,
    answer: oneshot::Sender<DesktopPanelResponse>,
    connection: Option<u64>,
    /// The last refusal, for when a desktop that has not answered never does.
    refusal: Option<DesktopPanelResponse>,
}

/// A group action, whose answers all go to the waiting call with the name of their Mac.
#[derive(Debug)]
struct EachMac {
    /// The connection and name of each Mac that has the request and has not answered.
    asked: Vec<(u64, String)>,
    /// Has room for one answer of each.
    answers: mpsc::Sender<(String, PanelResponseFrame)>,
}

#[derive(Debug)]
struct Subscriber {
    connection: u64,
    files_thread: Option<String>,
    files_only: bool,
    /// The desktop advertised that it hosts agent browser tabs (`hostsAgentTabs`).
    hosts_agent_tabs: bool,
    /// The desktop advertised that it answers group actions (`hostsPanelGroups`).
    hosts_panel_groups: bool,
    /// What agents call this Mac.
    mac: String,
    tx: mpsc::Sender<PanelRequestFrame>,
}

#[derive(Debug, Default)]
struct State {
    subscribers: Vec<Subscriber>,
    pending: HashMap<String, Pending>,
}

#[derive(Clone, Debug, Default)]
pub struct PanelBroker {
    inner: Arc<Mutex<State>>,
}

struct Waiting {
    broker: PanelBroker,
    id: String,
}

impl Drop for Waiting {
    fn drop(&mut self) {
        self.broker.state().pending.remove(&self.id);
    }
}

/// A group action on its way: the answers so far, and the Macs that have not answered.
struct Asking {
    answers: mpsc::Receiver<(String, PanelResponseFrame)>,
    silent: Vec<String>,
    _guard: Waiting,
}

impl Asking {
    /// The next answer, or `None` once every Mac that got the request has answered or at
    /// `deadline`.
    async fn next(&mut self, deadline: Instant) -> Option<(String, PanelResponseFrame)> {
        let (mac, frame) = tokio::time::timeout_at(deadline, self.answers.recv())
            .await
            .ok()??;
        if let Some(at) = self.silent.iter().position(|name| *name == mac) {
            self.silent.remove(at);
        }
        Some((mac, frame))
    }
}

/// The answer of the Mac that acted, or its refusal.
fn reply(mac: String, frame: PanelResponseFrame) -> Result<PanelGroupReply, PanelError> {
    let refused = |message| {
        Err(PanelError {
            reason: "rejected",
            message,
        })
    };
    let panel = frame.response.panel;
    match frame.group_answer {
        Some(answer) if panel.ok => Ok(PanelGroupReply { mac, answer }),
        None if panel.ok => refused(format!(
            "{mac} answered without a result. It may run an older Conn."
        )),
        _ => refused(
            panel
                .error
                .unwrap_or_else(|| format!("{mac} refused without a reason.")),
        ),
    }
}

/// The one Mac that opens a new window.
fn choose_mac<'a>(
    macs: &[&'a Subscriber],
    wanted: Option<&str>,
) -> Result<&'a Subscriber, PanelError> {
    let names = || {
        let mut names: Vec<_> = macs.iter().map(|s| s.mac.as_str()).collect();
        names.sort_unstable();
        names.join(", ")
    };
    let refused = |message| {
        Err(PanelError {
            reason: "rejected",
            message,
        })
    };
    let Some(wanted) = wanted else {
        return match macs {
            [only] => Ok(only),
            _ => refused(format!(
                "Several Macs are connected, and a new window opens on one: {}. Pass its name as mac.",
                names()
            )),
        };
    };
    let mut named = macs.iter().filter(|s| s.mac == wanted);
    match (named.next(), named.next()) {
        (Some(mac), None) => Ok(mac),
        (None, _) => refused(format!(
            "No connected Mac that can open windows is named {wanted}. Connected: {}.",
            names()
        )),
        (Some(_), Some(_)) => refused(format!(
            "More than one connected Mac is named {wanted}, so Conn cannot tell which one to use. Ask the user to rename one."
        )),
    }
}

impl PanelBroker {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.inner.lock().expect("panel broker lock poisoned")
    }

    pub fn subscribe(&self) -> Result<mpsc::Receiver<PanelRequestFrame>, PanelError> {
        self.subscribe_for(0, None, false)
    }

    pub fn subscribe_for(
        &self,
        connection: u64,
        files_thread: Option<String>,
        files_only: bool,
    ) -> Result<mpsc::Receiver<PanelRequestFrame>, PanelError> {
        self.subscribe_with(connection, files_thread, files_only, false)
    }

    /// A desktop that hosts agent browser tabs (the GPUI host) and says so.
    pub fn subscribe_tab_host(&self) -> Result<mpsc::Receiver<PanelRequestFrame>, PanelError> {
        self.subscribe_with(0, None, false, true)
    }

    pub fn subscribe_with(
        &self,
        connection: u64,
        files_thread: Option<String>,
        files_only: bool,
        hosts_agent_tabs: bool,
    ) -> Result<mpsc::Receiver<PanelRequestFrame>, PanelError> {
        self.subscribe_frame(
            connection,
            PanelSubscriptionFrame {
                subscription: DesktopPanelSubscription {
                    panel: AgentPanelSubscribeInput { device_name: None },
                    files_thread,
                    files_only,
                    hosts_agent_tabs,
                },
                hosts_panel_groups: false,
            },
        )
    }

    /// A desktop's own subscription, as it sent it over `connection`.
    pub fn subscribe_frame(
        &self,
        connection: u64,
        frame: PanelSubscriptionFrame,
    ) -> Result<mpsc::Receiver<PanelRequestFrame>, PanelError> {
        let input = frame.subscription;
        let mut state = self.state();
        state.subscribers.retain(|tx| !tx.tx.is_closed());
        if state.subscribers.len() >= MAX_DESKTOPS {
            return Err(PanelError {
                reason: "rejected",
                message: "Too many Conn desktops are connected.".into(),
            });
        }
        let (tx, rx) = mpsc::channel(QUEUE_CAPACITY);
        state.subscribers.push(Subscriber {
            tx,
            connection,
            files_thread: input.files_thread,
            files_only: input.files_only,
            hosts_agent_tabs: input.hosts_agent_tabs,
            hosts_panel_groups: frame.hosts_panel_groups,
            mac: input
                .panel
                .device_name
                .map(|name| name.trim().to_owned())
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| "Conn desktop".into()),
        });
        Ok(rx)
    }

    pub fn has_desktop(&self) -> bool {
        self.state()
            .subscribers
            .iter()
            .any(|s| !s.files_only && !s.tx.is_closed())
    }

    /// Whether a connected desktop advertised that it hosts agent browser tabs.
    pub fn has_tab_host(&self) -> bool {
        self.state()
            .subscribers
            .iter()
            .any(|s| !s.files_only && s.hosts_agent_tabs && !s.tx.is_closed())
    }

    /// Like [`Self::show`], but only desktops that host agent browser tabs get the request. Any
    /// other desktop (the Electron app) is left alone: it would open an empty panel and never
    /// register a tab.
    pub async fn show_to_tab_hosts(
        &self,
        request: AgentPanelRequest,
        timeout: Duration,
    ) -> Result<AgentPanelResponse, PanelError> {
        self.show_inner(request, None, true, timeout)
            .await
            .map(|answer| answer.panel)
    }

    pub fn respond(&self, response: AgentPanelResponse) {
        self.respond_from(
            0,
            DesktopPanelResponse {
                panel: response,
                selection: None,
            }
            .into(),
        );
    }

    pub fn respond_from(&self, connection: u64, frame: PanelResponseFrame) {
        let mut state = self.state();
        let id = &frame.response.panel.request_id;
        let entry = match state.pending.get_mut(id) {
            None => return,
            Some(Pending::EachMac(entry)) => {
                let Some(at) = entry
                    .asked
                    .iter()
                    .position(|(asked, _)| *asked == connection)
                else {
                    return;
                };
                let (_, mac) = entry.asked.remove(at);
                let answers = entry.answers.clone();
                // Without its entry the call sees the answers end.
                if entry.asked.is_empty() {
                    state.pending.remove(id);
                }
                let _ = answers.try_send((mac, frame));
                return;
            }
            Some(Pending::First(entry)) => entry,
        };
        let response = frame.response;
        if entry.connection.is_some_and(|id| id != connection) {
            return;
        }
        entry.remaining = entry.remaining.saturating_sub(1);
        if !response.panel.ok && entry.remaining > 0 {
            entry.refusal = Some(response);
        } else if let Some(Pending::First(entry)) = state.pending.remove(&response.panel.request_id)
        {
            let _ = entry.answer.send(response);
        }
    }

    /// Sends `action` to the Macs `choose` takes of those that answer group actions.
    fn ask(
        &self,
        mut request: AgentPanelRequest,
        action: PanelGroupAction,
        choose: impl for<'a> FnOnce(Vec<&'a Subscriber>) -> Result<Vec<&'a Subscriber>, PanelError>,
    ) -> Result<Asking, PanelError> {
        let mut state = self.state();
        state.subscribers.retain(|s| !s.tx.is_closed());
        let mut macs: Vec<&Subscriber> = Vec::new();
        for subscriber in &state.subscribers {
            // A desktop that renews its subscription can have two for a moment: the last counts.
            macs.retain(|s| s.connection != subscriber.connection);
            if subscriber.hosts_panel_groups && !subscriber.files_only {
                macs.push(subscriber);
            }
        }
        if macs.is_empty() {
            return Err(PanelError {
                reason: "no_desktop",
                message: "No connected Conn for Mac can address panels by id or open them in windows. Ask the user to open Conn on their Mac, or to update it if it is open.".into(),
            });
        }
        let macs = choose(macs)?;
        if state.pending.len() >= MAX_PENDING {
            return Err(PanelError {
                reason: "rejected",
                message: "Too many panel requests are waiting for Conn.".into(),
            });
        }
        let id = conn_support::uuid_v4();
        request.request_id.clone_from(&id);
        let frame = PanelRequestFrame {
            request: DesktopPanelRequest {
                panel: request,
                files_action: None,
            },
            group_action: Some(action),
        };
        let silent: Vec<_> = macs.iter().map(|s| s.mac.clone()).collect();
        let asked: Vec<_> = macs
            .into_iter()
            .filter(|s| s.tx.try_send(frame.clone()).is_ok())
            .map(|s| (s.connection, s.mac.clone()))
            .collect();
        if asked.is_empty() {
            return Err(PanelError {
                reason: "rejected",
                message: "Conn could not receive the panel request.".into(),
            });
        }
        let (tx, answers) = mpsc::channel(asked.len());
        let entry = EachMac { asked, answers: tx };
        state.pending.insert(id.clone(), Pending::EachMac(entry));
        Ok(Asking {
            answers,
            silent,
            _guard: Waiting {
                broker: self.clone(),
                id,
            },
        })
    }

    /// Opens a new window on `mac`, which may be left out when one Mac can.
    pub async fn open_window(
        &self,
        request: AgentPanelRequest,
        action: PanelGroupAction,
        mac: Option<&str>,
        timeout: Duration,
    ) -> Result<PanelGroupReply, PanelError> {
        let mut asking = self.ask(request, action, |macs| Ok(vec![choose_mac(&macs, mac)?]))?;
        match asking.next(Instant::now() + timeout).await {
            Some((mac, frame)) => reply(mac, frame),
            None => Err(PanelError {
                reason: "timeout",
                message: format!(
                    "{} did not open the window within {} s.",
                    asking.silent.join(", "),
                    timeout.as_secs_f64()
                ),
            }),
        }
    }

    /// Asks every Mac to act on the id in `action`. The one that has it answers.
    pub async fn ask_owner(
        &self,
        request: AgentPanelRequest,
        action: PanelGroupAction,
        timeout: Duration,
    ) -> Result<PanelGroupReply, PanelError> {
        let id = action.target().unwrap_or("that id").to_owned();
        let mut asking = self.ask(request, action, |macs| Ok(macs))?;
        let deadline = Instant::now() + timeout;
        while let Some((mac, frame)) = asking.next(deadline).await {
            if frame.group_answer != Some(PanelGroupAnswer::UnknownId) {
                return reply(mac, frame);
            }
        }
        Err(if asking.silent.is_empty() {
            PanelError {
                reason: "rejected",
                message: format!(
                    "No connected Mac has {id} open. It may be closed, or be the tab of another thread. panel_list_tools lists what is open."
                ),
            }
        } else {
            PanelError {
                reason: "timeout",
                message: format!(
                    "No answer from {} within {} s, and no other connected Mac has {id}.",
                    asking.silent.join(", "),
                    timeout.as_secs_f64()
                ),
            }
        })
    }

    /// What every Mac has open. Once one has answered, the others have [`LIST_GRACE`].
    pub async fn open_panels(
        &self,
        request: AgentPanelRequest,
        timeout: Duration,
    ) -> Result<OpenPanels, PanelError> {
        let mut asking = self.ask(request, PanelGroupAction::List, |macs| Ok(macs))?;
        let mut deadline = Instant::now() + timeout;
        let mut open = OpenPanels::default();
        let mut first = true;
        while let Some((mac, frame)) = asking.next(deadline).await {
            if std::mem::take(&mut first) {
                deadline = deadline.min(Instant::now() + LIST_GRACE);
            }
            let reason = match reply(mac.clone(), frame) {
                Ok(PanelGroupReply {
                    answer: PanelGroupAnswer::Listed { tabs, groups },
                    ..
                }) => {
                    open.macs.push(MacPanels { mac, tabs, groups });
                    continue;
                }
                Ok(_) => "It answered without a list. It may run another version of Conn.".into(),
                Err(refusal) => refusal.message,
            };
            open.unanswered.push(SilentMac { mac, reason });
        }
        let silent = asking.silent.drain(..).map(|mac| SilentMac {
            mac,
            reason: "It did not answer in time.".into(),
        });
        open.unanswered.extend(silent);
        open.macs.sort_by(|a, b| a.mac.cmp(&b.mac));
        open.unanswered.sort_by(|a, b| a.mac.cmp(&b.mac));
        Ok(open)
    }

    pub async fn show(
        &self,
        request: AgentPanelRequest,
        timeout: Duration,
    ) -> Result<AgentPanelResponse, PanelError> {
        self.show_action(request, None, timeout)
            .await
            .map(|answer| answer.panel)
    }

    pub async fn show_action(
        &self,
        request: AgentPanelRequest,
        files_action: Option<FilesAction>,
        timeout: Duration,
    ) -> Result<DesktopPanelResponse, PanelError> {
        self.show_inner(request, files_action, false, timeout).await
    }

    async fn show_inner(
        &self,
        mut request: AgentPanelRequest,
        files_action: Option<FilesAction>,
        tab_hosts_only: bool,
        timeout: Duration,
    ) -> Result<DesktopPanelResponse, PanelError> {
        let (answer, guard) = {
            let mut state = self.state();
            state.subscribers.retain(|tx| !tx.tx.is_closed());
            if state.subscribers.is_empty()
                || (files_action.is_none()
                    && state
                        .subscribers
                        .iter()
                        .all(|s| s.files_only || (tab_hosts_only && !s.hosts_agent_tabs)))
            {
                return Err(PanelError {
                    reason: "no_desktop",
                    message: "No Conn desktop app is connected to this server, so nothing can show the panel. Ask the user to open Conn on their Mac.".into(),
                });
            }
            if state.pending.len() >= MAX_PENDING {
                return Err(PanelError {
                    reason: "rejected",
                    message: "Too many panel requests are waiting for Conn.".into(),
                });
            }
            request.request_id = conn_support::uuid_v4();
            let (tx, rx) = oneshot::channel();
            let mut remaining = 0;
            let targets: Vec<_> = state
                .subscribers
                .iter()
                .filter(|s| {
                    if files_action.is_some() {
                        s.files_thread.as_deref() == Some(&request.thread_id)
                    } else {
                        !s.files_only && (!tab_hosts_only || s.hosts_agent_tabs)
                    }
                })
                .collect();
            if files_action.is_some() && targets.len() != 1 {
                return Err(PanelError {
                    reason: "rejected",
                    message: if targets.is_empty() {
                        "Open this thread in Conn for Mac to use Files."
                    } else {
                        "This thread is open in multiple windows. Keep it open in one to use Files."
                    }
                    .into(),
                });
            }
            let connection = files_action
                .as_ref()
                .and_then(|_| targets.first().map(|s| s.connection));
            let envelope = PanelRequestFrame::from(DesktopPanelRequest {
                panel: request.clone(),
                files_action,
            });
            for subscriber in targets {
                if subscriber.tx.try_send(envelope.clone()).is_ok() {
                    remaining += 1;
                }
            }
            if remaining == 0 {
                return Err(PanelError {
                    reason: "rejected",
                    message: "Conn could not receive the panel request.".into(),
                });
            }
            state.pending.insert(
                request.request_id.clone(),
                Pending::First(Box::new(FirstSuccess {
                    remaining,
                    connection,
                    answer: tx,
                    refusal: None,
                })),
            );
            (
                rx,
                Waiting {
                    broker: self.clone(),
                    id: request.request_id.clone(),
                },
            )
        };
        let panel = conn_contract::to_json(&request.panel);
        let panel = panel.as_str().unwrap_or("requested");
        let answered = match tokio::time::timeout(timeout, answer).await {
            Ok(answer) => answer.ok(),
            // One desktop refused and another stayed silent: the refusal says why.
            Err(_) => match self.state().pending.remove(&guard.id) {
                Some(Pending::First(entry)) => entry.refusal,
                _ => None,
            },
        };
        drop(guard);
        match answered {
            Some(mut response) if response.panel.ok => {
                response
                    .panel
                    .device_name
                    .get_or_insert_with(|| "Conn desktop".into());
                Ok(response)
            }
            Some(response) => Err(PanelError {
                reason: "rejected",
                message: response
                    .panel
                    .error
                    .unwrap_or_else(|| format!("Conn could not show the {panel} panel.")),
            }),
            None => Err(PanelError {
                reason: "timeout",
                message: format!(
                    "No Conn desktop showed the {panel} panel within {} s.",
                    timeout.as_secs_f64()
                ),
            }),
        }
    }
}

impl From<PanelError> for PanelPortError {
    fn from(e: PanelError) -> Self {
        Self {
            reason: e.reason,
            message: e.message,
        }
    }
}

impl PanelsPort for PanelBroker {
    fn has_desktop(&self) -> bool {
        PanelBroker::has_desktop(self)
    }

    fn has_tab_host(&self) -> bool {
        PanelBroker::has_tab_host(self)
    }

    fn show(
        &self,
        request: AgentPanelRequest,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<AgentPanelResponse, PanelPortError>> {
        Box::pin(async move {
            PanelBroker::show(self, request, timeout)
                .await
                .map_err(Into::into)
        })
    }

    fn show_to_tab_hosts(
        &self,
        request: AgentPanelRequest,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<AgentPanelResponse, PanelPortError>> {
        Box::pin(async move {
            PanelBroker::show_to_tab_hosts(self, request, timeout)
                .await
                .map_err(Into::into)
        })
    }

    fn show_action(
        &self,
        request: AgentPanelRequest,
        files_action: Option<FilesAction>,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<DesktopPanelResponse, PanelPortError>> {
        Box::pin(async move {
            PanelBroker::show_action(self, request, files_action, timeout)
                .await
                .map_err(Into::into)
        })
    }
    fn open_window(
        &self,
        request: AgentPanelRequest,
        action: PanelGroupAction,
        mac: Option<String>,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<PanelGroupReply, PanelPortError>> {
        Box::pin(async move {
            PanelBroker::open_window(self, request, action, mac.as_deref(), timeout)
                .await
                .map_err(Into::into)
        })
    }

    fn ask_owner(
        &self,
        request: AgentPanelRequest,
        action: PanelGroupAction,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<PanelGroupReply, PanelPortError>> {
        Box::pin(async move {
            PanelBroker::ask_owner(self, request, action, timeout)
                .await
                .map_err(Into::into)
        })
    }

    fn open_panels(
        &self,
        request: AgentPanelRequest,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<OpenPanels, PanelPortError>> {
        Box::pin(async move {
            PanelBroker::open_panels(self, request, timeout)
                .await
                .map_err(Into::into)
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use conn_contract::{
        AgentPanelRequest, from_json,
        source::{PanelGroupAction, PanelRequestFrame},
    };
    use conn_mcp::PanelsPort;
    use serde_json::json;
    use tokio::{sync::mpsc::Receiver, time::Instant};

    use super::{MAX_DESKTOPS, MAX_PENDING, PanelBroker, PanelError, QUEUE_CAPACITY};

    fn request() -> AgentPanelRequest {
        from_json(json!({"requestId":"pending", "threadId":"t", "panel":"mcp", "focusWindow":true}))
            .expect("panel request fixture")
    }

    #[tokio::test(flavor = "current_thread")]
    async fn no_desktop_and_dropped_subscriptions_fail_clearly() {
        let broker = PanelBroker::default();
        assert_eq!(
            broker
                .show(request(), Duration::from_secs(15))
                .await
                .expect_err("no desktop should fail")
                .reason,
            "no_desktop",
            "missing desktop must return no_desktop"
        );
        let _linked = broker
            .subscribe_for(1, Some("t".into()), true)
            .expect("files-only subscribe");
        assert!(
            !broker.has_desktop(),
            "files-only subscription does not count as desktop"
        );
        let rx = broker.subscribe().expect("desktop subscribe");
        assert!(broker.has_desktop(), "desktop subscription counts");
        drop(rx);
        assert!(
            !broker.has_desktop(),
            "dropped desktop subscription clears availability"
        );
        assert_eq!(
            broker
                .show(request(), Duration::from_secs(15))
                .await
                .expect_err("dropped desktop should fail")
                .reason,
            "no_desktop",
            "dropped desktop must return no_desktop"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn only_desktops_that_host_tabs_get_a_tab_host_request() {
        let broker = PanelBroker::default();
        let mut electron = broker.subscribe().expect("electron subscribe");
        assert!(
            broker.has_desktop() && !broker.has_tab_host(),
            "plain desktop is not a tab host"
        );
        assert_eq!(
            broker
                .show_to_tab_hosts(request(), Duration::from_secs(1))
                .await
                .expect_err("no tab host should fail")
                .reason,
            "no_desktop",
            "tab host request without tab host must return no_desktop"
        );
        assert!(electron.try_recv().is_err(), "the Electron app was asked");
        let _files = broker
            .subscribe_with(1, Some("t".into()), true, true)
            .expect("files-only subscribe");
        assert!(
            !broker.has_tab_host(),
            "files-only subscription cannot host tabs"
        );
        let mut gpui = broker.subscribe_tab_host().expect("gpui subscribe");
        assert!(broker.has_tab_host(), "gpui subscription hosts tabs");
        let (answer, ()) = tokio::join!(
            PanelsPort::show_to_tab_hosts(&broker, request(), Duration::from_secs(2)),
            async {
                let shown = gpui.recv().await.expect("gpui receives request");
                broker.respond(
                    from_json(json!({"requestId":shown.request_id,"ok":true,"deviceName":"GPUI"}))
                        .expect("panel response"),
                );
            }
        );
        assert_eq!(
            answer.expect("gpui answer").device_name,
            Some("GPUI".into()),
            "tab host response must return GPUI device name"
        );
        assert!(electron.try_recv().is_err(), "the Electron app was asked");
        let (shown, ()) = tokio::join!(broker.show(request(), Duration::from_secs(2)), async {
            let first = electron.recv().await.expect("electron receives request");
            let second = gpui.recv().await.expect("gpui receives request");
            assert_eq!(first, second, "ordinary request fans out identically");
            broker.respond(
                from_json(json!({"requestId":first.request_id,"ok":true})).expect("ok response"),
            );
        });
        assert!(shown.expect("ordinary show").ok, "ordinary show succeeds");
        drop(gpui);
        assert!(
            !broker.has_tab_host(),
            "dropping gpui clears tab host availability"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn fans_out_and_waits_past_a_refusal_for_the_first_success() {
        let broker = PanelBroker::default();
        let mut old = broker.subscribe().expect("first subscribe");
        let mut mac = broker.subscribe().expect("second subscribe");
        let (result, ()) = tokio::join!(broker.show(request(), Duration::from_secs(15)), async {
            let first = old.recv().await.expect("first receives");
            let second = mac.recv().await.expect("second receives");
            assert_eq!(first, second, "both subscribers receive identical envelope");
            broker.respond(
                from_json(json!({"requestId":first.request_id, "ok":false, "error":"Old desktop"}))
                    .expect("refusal"),
            );
            broker.respond(
                from_json(json!({"requestId":second.request_id, "ok":true, "deviceName":"Mac"}))
                    .expect("success"),
            );
        });
        assert_eq!(
            result.expect("first success wins").device_name,
            Some("Mac".into()),
            "second subscriber success should win after first refusal"
        );
        assert!(
            broker.state().pending.is_empty(),
            "completed request must clear pending map"
        );
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn all_refused_timeout_and_cancel_release_pending_requests() {
        let broker = PanelBroker::default();
        let mut desktop = broker.subscribe().expect("desktop subscribe");
        let (answer, ()) = tokio::join!(broker.show(request(), Duration::from_secs(1)), async {
            let request = desktop.recv().await.expect("desktop receives");
            broker.respond(
                from_json(
                    json!({"requestId":request.request_id,"ok":false,"error":"No MCP panel."}),
                )
                .expect("refusal"),
            );
        });
        assert_eq!(
            answer.expect_err("all refused should error").message,
            "No MCP panel.",
            "refusal message must propagate"
        );
        assert_eq!(
            broker
                .show(request(), Duration::from_secs(1))
                .await
                .expect_err("unanswered request times out")
                .reason,
            "timeout",
            "unanswered request must time out"
        );
        {
            let mut waiting = Box::pin(broker.show(request(), Duration::from_secs(15)));
            tokio::select! {
                _ = &mut waiting => panic!("unexpected completion"),
                _ = desktop.recv() => {}
            }
        }
        assert!(
            broker.state().pending.is_empty(),
            "cancelled waits release pending entries"
        );

        // Devices waits no longer than any panel, and a refusal outlasts a desktop that stays silent.
        let devices = || -> AgentPanelRequest {
            from_json(
                json!({"requestId":"pending", "threadId":"t", "panel":"devices",
                "target":{"kind":"node","name":"mini"}, "focusWindow":true}),
            )
            .expect("devices request")
        };
        let started = tokio::time::Instant::now();
        let silent = broker
            .show(devices(), Duration::from_secs(15))
            .await
            .expect_err("no answer");
        assert_eq!(started.elapsed(), Duration::from_secs(15));
        assert_eq!(
            (silent.reason, silent.message.as_str()),
            (
                "timeout",
                "No Conn desktop showed the devices panel within 15 s."
            )
        );
        let _older = broker.subscribe().expect("a second desktop");
        while desktop.try_recv().is_ok() {}
        let (refused, ()) = tokio::join!(broker.show(devices(), Duration::from_secs(15)), async {
            let request = desktop.recv().await.expect("desktop receives");
            broker.respond(
                from_json(
                    json!({"requestId":request.request_id,"ok":false,"error":"mini is offline."}),
                )
                .expect("refusal"),
            );
        });
        let refused = refused.expect_err("nobody showed it");
        assert_eq!(
            (refused.reason, refused.message.as_str()),
            ("rejected", "mini is offline.")
        );
        assert!(
            broker.state().pending.is_empty(),
            "a timeout and a refusal release pending entries"
        );
        broker.respond(
            from_json(json!({"requestId":"unknown","ok":true})).expect("unknown response"),
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn subscribers_and_queues_are_bounded() {
        let broker = PanelBroker::default();
        let subscriptions: Vec<_> = (0..MAX_DESKTOPS)
            .map(|_| broker.subscribe().expect("within limit"))
            .collect();
        assert!(
            broker.subscribe().is_err(),
            "subscriber beyond MAX_DESKTOPS must fail"
        );
        drop(subscriptions);
        assert!(
            broker.subscribe().is_ok(),
            "dropping subscribers frees slots"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pending_waits_are_bounded_and_aborting_releases_every_slot() {
        let broker = PanelBroker::default();
        let mut desktop = broker.subscribe().expect("desktop subscribe");
        let mut waits = Vec::new();
        for _ in 0..MAX_PENDING {
            let broker = broker.clone();
            waits.push(tokio::spawn(async move {
                broker.show(request(), Duration::from_secs(15)).await
            }));
            desktop.recv().await.expect("desktop receives queued wait");
        }
        assert_eq!(
            broker
                .show(request(), Duration::from_secs(15))
                .await
                .expect_err("over MAX_PENDING must fail")
                .message,
            "Too many panel requests are waiting for Conn.",
            "error message must match contract"
        );
        for wait in waits {
            wait.abort();
            assert!(
                wait.await.expect_err("aborted task").is_cancelled(),
                "wait task must cancel cleanly"
            );
        }
        assert!(
            broker.state().pending.is_empty(),
            "aborting waits must release every pending slot"
        );
    }

    /// A desktop that answers group actions.
    fn mac(broker: &PanelBroker, connection: u64, name: &str) -> Receiver<PanelRequestFrame> {
        let frame = json!({"deviceName":name,"hostsAgentTabs":true,"hostsPanelGroups":true});
        broker
            .subscribe_frame(connection, from_json(frame).expect("subscription"))
            .expect("mac subscribes")
    }

    fn action(json: serde_json::Value) -> PanelGroupAction {
        from_json(json).expect("group action")
    }

    fn new_window() -> PanelGroupAction {
        action(json!({"kind":"open","window":{"kind":"new"},"panel":{"kind":"mcp"}}))
    }

    fn close() -> PanelGroupAction {
        action(json!({"kind":"close","id":"panel-1"}))
    }

    /// Takes the next request of `mac` and answers it from `connection`.
    async fn answer(
        broker: &PanelBroker,
        connection: u64,
        mac: &mut Receiver<PanelRequestFrame>,
        mut answer: serde_json::Value,
    ) {
        let asked = mac.recv().await.expect("the Mac is asked");
        assert!(asked.group_action.is_some());
        answer["requestId"] = json!(asked.request_id);
        broker.respond_from(connection, from_json(answer).expect("answer"));
    }

    const WAIT: Duration = Duration::from_secs(15);

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_new_window_opens_on_one_mac() {
        let broker = PanelBroker::default();
        let mut mini = mac(&broker, 1, "mini");
        let opened = |id: &str| json!({"ok":true,"groupAnswer":{"kind":"opened","panelId":id,"groupId":"group-1"}});

        // The only Mac needs no name.
        let (alone, ()) = tokio::join!(
            broker.open_window(request(), new_window(), None, WAIT),
            answer(&broker, 1, &mut mini, opened("panel-1"))
        );
        assert_eq!(alone.expect("the only Mac opens it").mac, "mini");

        let mut studio = mac(&broker, 2, " studio ");
        for (name, why) in [
            (None, "mini, studio"),
            (Some("laptop"), "Connected: mini, studio"),
        ] {
            let refused = broker
                .open_window(request(), new_window(), name, WAIT)
                .await
                .expect_err("no Mac is chosen");
            assert_eq!(refused.reason, "rejected");
            assert!(refused.message.contains(why), "{}", refused.message);
        }
        assert!(mini.try_recv().is_err() && studio.try_recv().is_err());

        // An answer that comes over another Mac's connection does not count.
        let (named, ()) = tokio::join!(
            broker.open_window(request(), new_window(), Some("studio"), WAIT),
            async {
                let asked = studio.recv().await.expect("the named Mac is asked");
                assert_eq!(asked.group_action, Some(new_window()));
                for (connection, id) in [(1, "panel-wrong"), (2, "panel-2")] {
                    let mut frame = opened(id);
                    frame["requestId"] = json!(asked.request_id);
                    broker.respond_from(connection, from_json(frame).expect("answer"));
                }
            }
        );
        let named = named.expect("the named Mac opens it");
        assert_eq!(named.mac, "studio");
        assert_eq!(
            conn_contract::to_json(&named.answer),
            json!({"kind":"opened","panelId":"panel-2","groupId":"group-1"})
        );
        assert!(mini.try_recv().is_err(), "the other Mac was asked");

        // Two Macs of one name cannot be told apart.
        let mut twin = mac(&broker, 3, "studio");
        let refused = broker
            .open_window(request(), new_window(), Some("studio"), WAIT)
            .await
            .expect_err("ambiguous");
        assert!(refused.message.contains("More than one"), "{refused}");
        assert!(studio.try_recv().is_err() && twin.try_recv().is_err());
        drop(twin);

        // A desktop that renews its subscription is still one Mac.
        let mut renewed = mac(&broker, 2, "studio");
        let silent = broker
            .open_window(request(), new_window(), Some("studio"), WAIT)
            .await
            .expect_err("no answer");
        assert_eq!(silent.reason, "timeout");
        assert!(silent.message.starts_with("studio did not"), "{silent}");
        assert!(renewed.try_recv().is_ok() && studio.try_recv().is_err());
        assert!(broker.state().pending.is_empty());
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn panel_groups_of_all_macs_are_listed() {
        let broker = PanelBroker::default();
        let mut older = broker.subscribe_tab_host().expect("an older desktop");
        let mut studio = mac(&broker, 1, "studio");
        let mut mini = mac(&broker, 2, "mini");
        let mut laptop = mac(&broker, 3, "laptop");
        let listed = |id: &str| json!({"ok":true,"groupAnswer":{"kind":"listed","tabs":[],"groups":[{"id":id,"panels":[]}]}});

        let started = Instant::now();
        let (open, ()) = tokio::join!(broker.open_panels(request(), WAIT), async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            answer(&broker, 1, &mut studio, listed("group-studio")).await;
            tokio::time::sleep(Duration::from_secs(1)).await;
            answer(&broker, 2, &mut mini, listed("group-mini")).await;
        });
        assert_eq!(
            started.elapsed(),
            Duration::from_secs(7),
            "2 s after the first answer, which took 5 s"
        );
        let open = open.expect("a list");
        let groups: Vec<_> = open
            .macs
            .iter()
            .map(|mac| (mac.mac.as_str(), mac.groups[0].id.as_str()))
            .collect();
        assert_eq!(groups, [("mini", "group-mini"), ("studio", "group-studio")]);
        let unanswered: Vec<_> = open.unanswered.iter().map(|s| s.mac.as_str()).collect();
        assert_eq!(unanswered, ["laptop"]);
        assert!(older.try_recv().is_err(), "an older desktop was asked");

        // With every answer in, the list does not wait. A refusal is told, too.
        laptop.recv().await.expect("the first request");
        let started = Instant::now();
        let (open, ..) = tokio::join!(
            broker.open_panels(request(), WAIT),
            answer(&broker, 1, &mut studio, listed("group-studio")),
            answer(&broker, 2, &mut mini, listed("group-mini")),
            answer(
                &broker,
                3,
                &mut laptop,
                json!({"ok":false,"error":"Conn is starting."})
            )
        );
        let open = open.expect("a list");
        assert_eq!(started.elapsed(), Duration::ZERO);
        assert_eq!(open.macs.len(), 2);
        assert_eq!(open.unanswered[0].mac, "laptop");
        assert_eq!(open.unanswered[0].reason, "Conn is starting.");
        assert!(broker.state().pending.is_empty());
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn the_mac_that_has_the_panel_answers() {
        let broker = PanelBroker::default();
        let mut one = mac(&broker, 1, "one");
        let mut two = mac(&broker, 2, "two");
        let unknown = || json!({"ok":false,"groupAnswer":{"kind":"unknownId"}});
        let refusal = || json!({"ok":false,"error":"The panel is busy."});
        let closed = || json!({"ok":true,"groupAnswer":{"kind":"closed","windowClosed":true}});

        for (first, second) in [(unknown(), refusal()), (refusal(), unknown())] {
            let (refused, ()) = tokio::join!(broker.ask_owner(request(), close(), WAIT), async {
                answer(&broker, 1, &mut one, first).await;
                answer(&broker, 2, &mut two, second).await;
            });
            assert_eq!(
                refused.expect_err("the owner refused").message,
                "The panel is busy."
            );
        }
        for (first, second, owner) in [(unknown(), closed(), "two"), (closed(), unknown(), "one")] {
            let (done, ()) = tokio::join!(broker.ask_owner(request(), close(), WAIT), async {
                answer(&broker, 1, &mut one, first).await;
                answer(&broker, 2, &mut two, second).await;
            });
            assert_eq!(done.expect("the owner acted").mac, owner);
        }

        // Nobody has it, which one Mac alone cannot say twice.
        let (gone, ()) = tokio::join!(broker.ask_owner(request(), close(), WAIT), async {
            let asked = one.recv().await.expect("one is asked");
            for _ in 0..2 {
                let mut frame = unknown();
                frame["requestId"] = json!(asked.request_id);
                broker.respond_from(1, from_json(frame).expect("answer"));
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
            answer(&broker, 2, &mut two, unknown()).await;
        });
        let gone = gone.expect_err("unknown everywhere");
        assert_eq!(gone.reason, "rejected");
        assert!(gone.message.contains("No connected Mac has panel-1"));

        // A silent Mac may be the one that has it.
        let (silent, ()) = tokio::join!(
            broker.ask_owner(request(), close(), WAIT),
            answer(&broker, 1, &mut one, unknown())
        );
        let silent = silent.expect_err("two never answers");
        assert_eq!(silent.reason, "timeout");
        assert!(silent.message.contains("No answer from two"), "{silent}");
        assert!(broker.state().pending.is_empty());
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn group_actions_skip_older_desktops_and_leave_nothing_pending() {
        let broker = PanelBroker::default();
        let mut older = broker.subscribe_tab_host().expect("an older desktop");
        let files = json!({"filesThread":"t","filesOnly":true,"hostsPanelGroups":true});
        let mut files = broker
            .subscribe_frame(9, from_json(files).expect("subscription"))
            .expect("a files-only link");
        let started = Instant::now();
        let refusals: [PanelError; 3] = [
            broker
                .open_window(request(), new_window(), None, WAIT)
                .await
                .expect_err("open"),
            broker
                .ask_owner(request(), close(), WAIT)
                .await
                .expect_err("close"),
            broker.open_panels(request(), WAIT).await.expect_err("list"),
        ];
        for refused in refusals {
            assert_eq!(refused.reason, "no_desktop");
            assert!(refused.message.contains("update it"), "{refused}");
        }
        assert_eq!(started.elapsed(), Duration::ZERO, "it fails at once");
        assert!(older.try_recv().is_err() && files.try_recv().is_err());

        // A dropped call leaves nothing, and a late answer is no one's.
        let mut studio = mac(&broker, 1, "studio");
        let asked = {
            let mut waiting = Box::pin(broker.ask_owner(request(), close(), WAIT));
            tokio::select! {
                _ = &mut waiting => panic!("unexpected completion"),
                asked = studio.recv() => asked.expect("studio is asked"),
            }
        };
        assert!(broker.state().pending.is_empty());
        broker.respond_from(
            1,
            from_json(json!({"requestId":asked.request_id,"ok":true})).expect("answer"),
        );

        // They share the limit on waiting requests with every other panel request.
        let mut waits = Vec::new();
        for turn in 0..MAX_PENDING {
            let broker = broker.clone();
            waits.push(tokio::spawn(async move {
                if turn % 2 == 0 {
                    broker.show(request(), WAIT).await.map(drop)
                } else {
                    broker.ask_owner(request(), close(), WAIT).await.map(drop)
                }
            }));
            studio.recv().await.expect("studio is asked");
            while older.try_recv().is_ok() {}
        }
        for refused in [
            broker.ask_owner(request(), close(), WAIT).await.map(drop),
            broker.show(request(), WAIT).await.map(drop),
        ] {
            let refused = refused.expect_err("over the limit");
            assert!(refused.message.contains("Too many"), "{refused}");
        }
        for wait in waits {
            wait.abort();
            assert!(wait.await.expect_err("aborted").is_cancelled());
        }
        assert!(broker.state().pending.is_empty());

        // A Mac whose queue is full cannot get the request, and the call does not wait for it.
        for _ in 0..QUEUE_CAPACITY {
            let mut waiting = Box::pin(broker.ask_owner(request(), close(), WAIT));
            assert!(still_waiting(&mut waiting).await);
        }
        let full = broker
            .ask_owner(request(), close(), WAIT)
            .await
            .expect_err("the queue is full");
        assert!(full.message.contains("could not receive"), "{full}");
        assert!(broker.state().pending.is_empty());
    }

    /// Polls `future` once: whether it is still waiting.
    async fn still_waiting<F: Future + Unpin>(future: &mut F) -> bool {
        std::future::poll_fn(|cx| {
            std::task::Poll::Ready(std::pin::Pin::new(&mut *future).poll(cx).is_pending())
        })
        .await
    }
}
