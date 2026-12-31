//! The Macs of the Devices panel: what it reads from the Hub and each Mac's relay, the switches it writes, and the
//! device each thread has open.
//!
//! The Hub's registry decides everything shown. The app hands it over on every `node.updated` ([`DeviceFleet`]); the
//! panel reads it itself when it opens, on Refresh and after a switch. A switch moves only once the Hub answered with
//! the new record, never before.
//!
//! After the Hub refused this device ([`DeviceFleet::refused`]) the panel starts nothing by itself: no read, no poll and
//! no connection. What the user opens or changes is still asked for, with the one read that shows what came of it
//! ([`FleetState::owed`]): the Hub may refuse a device its notices and still grant it a Mac. The other reads go on once
//! the app says that access is back.
//!
//! Each such request is one attempt: nothing tries again by itself, and no list that comes in connects a device. A stream
//! starts then only for the thread that shows it, by its own Open, Start or Reconnect ([`FleetState::connects`]).
//!
//! A Mac's devices come from its relay, once a platform there is ready. When the Mac goes away its list and stream go at
//! once. The device a thread has open stays remembered, and streams again when the Mac is back and still runs it.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use conn_client::device_hub::{
    DevicePlatform, HttpClient, RelayDevice, launch_app, list_devices, open_device,
    relay_http_client, shutdown_device,
};
use conn_orbit::ProfileError;
use conn_orbit::fleet::{DeviceAccess, NodeSwitches, OrbitFleetNode, OrbitNodeTool};
use conn_state::PanelOwner;
use gpui_kit::Context;

use super::DevicePanel;
use super::macs::{self, DeviceFleet, Need};
use super::stream::{DeviceKey, DeviceSource, Failure, StreamStatus, offline_text};
use super::vm_stream::ScreenTarget;

/// How often the Hub's Tool records are read while a Mac on screen sets itself up. They have no event of their own.
const SETUP_POLL: std::time::Duration = std::time::Duration::from_secs(5);

/// Why something is not read or connected after the Hub refused this device.
pub(super) const REFUSED: &str = "The Orbit Hub refused this device. Refresh to ask again.";
/// The same for the open device.
pub(super) const REFUSED_STREAM: &str =
    "The Orbit Hub refused this device. Reconnect to ask again.";

/// The first wait before a Mac's list is read again. It grows by as much each time.
const LIST_RETRY: std::time::Duration = if cfg!(any(test, feature = "test-support")) {
    std::time::Duration::from_millis(50)
} else {
    std::time::Duration::from_secs(2)
};
/// How often it is read again.
const LIST_RETRIES: u32 = 3;

/// The page of the panel while no device or screen is open.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum Page {
    /// "Turn on a Mac" or the list, as the fleet has it.
    #[default]
    List,
    Manage,
    /// How to install what a platform needs on a Mac.
    Need {
        node: String,
        need: Need,
    },
}

/// The devices of one Mac.
#[derive(Debug, Default)]
pub(super) struct Inventory {
    /// The platforms it was read for. Another set reads it again.
    platforms: [bool; 2],
    /// Names the newest read. Older answers are dropped.
    generation: u64,
    pub(super) loading: bool,
    /// The last answer. `None` until the first one.
    pub(super) devices: Option<Vec<RelayDevice>>,
    pub(super) error: Option<String>,
}

/// The device a thread has open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct OpenDevice {
    pub(super) node: String,
    pub(super) device: RelayDevice,
    /// The Mac serves it as listed. Unset while the Mac is away, until its next list confirms the device.
    pub(super) confirmed: bool,
}

impl OpenDevice {
    pub(super) fn key(&self) -> DeviceKey {
        DeviceKey {
            node: self.node.clone(),
            device_id: self.device.id.clone(),
            name: self.device.name.clone(),
            platform: self.device.platform,
        }
    }
}

/// Whose panel something belongs to.
type Owner = Option<PanelOwner>;

pub(super) struct FleetState {
    pub(super) fleet: DeviceFleet,
    /// [`DeviceFleet::refused`] as the connections under way read it.
    refusal: Arc<AtomicBool>,
    /// The eligible Macs by name. `None` until the registry was read.
    pub(super) macs: Option<Vec<OrbitFleetNode>>,
    /// The newest [`DeviceFleet::read`] applied.
    applied: Option<u64>,
    /// Names the panel's own newest registry read.
    read: u64,
    pub(super) reading: bool,
    pub(super) read_error: Option<String>,
    http: Option<HttpClient>,
    pub(super) inventories: HashMap<String, Inventory>,
    inventory_reads: u64,
    /// The Macs whose devices the user's own action has read again: once, as soon as the panel shows.
    owed: HashSet<String>,
    /// The user refreshed, and the registry has not answered since.
    refreshes: bool,
    /// The user asked for the shown thread's device, which connects as soon as it can. Unset once they look elsewhere.
    pub(super) connects: bool,
    pub(super) tools: HashMap<String, Vec<OrbitNodeTool>>,
    polls_tools: bool,
    pub(super) page: Page,
    /// The Mac whose ⋯ menu is open.
    pub(super) menu: Option<String>,
    /// Macs with a switch the Hub has not answered yet.
    pub(super) writing: HashMap<String, NodeSwitches>,
    /// The Hub's refusal of the last switch, by Mac.
    pub(super) refused: HashMap<String, String>,
    pub(super) open: HashMap<Owner, OpenDevice>,
    /// The device a thread is starting.
    pub(super) starting: HashMap<Owner, OpenDevice>,
    /// Devices that are being powered off, by Mac and ID.
    pub(super) stopping: HashSet<(String, String)>,
    /// Why a thread's last device is not open.
    pub(super) notices: HashMap<Owner, String>,
    #[cfg(any(test, feature = "test-support"))]
    pub(super) relay: Option<url::Url>,
}

impl Default for FleetState {
    fn default() -> Self {
        Self {
            fleet: DeviceFleet::default(),
            refusal: Arc::default(),
            macs: None,
            applied: None,
            read: 0,
            reading: false,
            read_error: None,
            http: relay_http_client().ok(),
            inventories: HashMap::new(),
            inventory_reads: 0,
            owed: HashSet::new(),
            refreshes: false,
            connects: false,
            tools: HashMap::new(),
            polls_tools: false,
            page: Page::default(),
            menu: None,
            writing: HashMap::new(),
            refused: HashMap::new(),
            open: HashMap::new(),
            starting: HashMap::new(),
            stopping: HashSet::new(),
            notices: HashMap::new(),
            #[cfg(any(test, feature = "test-support"))]
            relay: None,
        }
    }
}

impl FleetState {
    pub(super) fn macs(&self) -> &[OrbitFleetNode] {
        self.macs.as_deref().unwrap_or_default()
    }

    pub(super) fn mac(&self, name: &str) -> Option<&OrbitFleetNode> {
        self.macs().iter().find(|mac| mac.name == name)
    }

    pub(super) fn tools(&self, name: &str) -> Option<&[OrbitNodeTool]> {
        self.tools.get(name).map(Vec::as_slice)
    }

    pub(super) fn is_local(&self, name: &str) -> bool {
        self.fleet
            .local_node
            .as_deref()
            .is_some_and(|local| local.eq_ignore_ascii_case(name))
    }

    fn source(&self, node: &str) -> Option<DeviceSource> {
        Some(DeviceSource {
            node: node.to_owned(),
            hub: self.fleet.hub.clone()?,
            http: self.http.clone()?,
            refused: Arc::clone(&self.refusal),
            lost: Arc::default(),
            #[cfg(any(test, feature = "test-support"))]
            relay: self.relay.clone(),
        })
    }
}

/// The platforms a Mac serves, in the order of [`Inventory::platforms`].
fn served(mac: &OrbitFleetNode) -> [bool; 2] {
    [DevicePlatform::Ios, DevicePlatform::Android].map(|platform| macs::serves(mac, platform))
}

/// Why the Hub kept a switch as it is.
fn refusal(node: &str, error: &ProfileError) -> String {
    match error {
        ProfileError::Hub { status: 403, .. } => {
            "This device can't change this. Only a device with Hub access can.".to_owned()
        }
        ProfileError::Hub { code, .. } if code == "operation.target_busy" => {
            format!("{node} is busy with another change. Try again when it is done.")
        }
        ProfileError::Hub { message, .. } if !message.trim().is_empty() => message.clone(),
        ProfileError::Unreachable(_) => {
            "Could not reach the Hub. The switches show what it last said.".to_owned()
        }
        _ => "The Hub did not accept the change.".to_owned(),
    }
}

impl DevicePanel {
    /// Every Mac's relay is the one at `relay` from now on.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_relay_for_test(&mut self, relay: url::Url) {
        self.hub.relay = Some(relay);
    }

    fn owner(&self) -> Owner {
        self.screen_owner().cloned()
    }

    pub(super) fn source(&self, node: &str) -> Option<DeviceSource> {
        self.hub.source(node)
    }

    /// The device the shown thread has open.
    pub(super) fn open_device(&self) -> Option<&OpenDevice> {
        self.hub.open.get(&self.owner())
    }

    pub(super) fn starting_device(&self) -> Option<&OpenDevice> {
        self.hub.starting.get(&self.owner())
    }

    pub(super) fn notice(&self) -> Option<&str> {
        self.hub.notices.get(&self.owner()).map(String::as_str)
    }

    pub(super) fn dismiss_notice(&mut self, cx: &mut Context<'_, Self>) {
        self.hub.notices.remove(&self.owner());
        cx.notify();
    }

    /// The fleet as the app last read it. The app calls this on every `node.updated`.
    pub fn set_fleet(&mut self, mut fleet: DeviceFleet, cx: &mut Context<'_, Self>) {
        let nodes = fleet.nodes.take();
        let read = fleet.read;
        let resumes = self.hub.fleet.refused && !fleet.refused && self.visible;
        self.hub.refusal.store(fleet.refused, Ordering::Release);
        self.hub.fleet = fleet;
        self.vm_set_refused();
        if let Some(nodes) = nodes.filter(|_| self.hub.applied != Some(read)) {
            self.hub.applied = Some(read);
            // A read that started before this answer knows less.
            self.hub.read += 1;
            self.hub.reading = false;
            self.apply_nodes(nodes, cx);
        } else {
            self.sync_screens(cx);
            if resumes || (self.visible && self.hub.macs.is_none() && !self.hub.reading) {
                self.read_macs(cx);
            }
            if resumes {
                self.load_tools(cx);
                self.sync_stream_session(cx);
                self.sync_event_log_stream(cx);
            }
        }
        if resumes {
            self.load_inventories(true, cx);
        }
        cx.notify();
    }

    /// Shows exactly what the registry says: new switches and statuses, and an end to everything it no longer allows.
    pub(super) fn apply_nodes(&mut self, nodes: Vec<OrbitFleetNode>, cx: &mut Context<'_, Self>) {
        let mut macs: Vec<_> = nodes.into_iter().filter(macs::is_eligible).collect();
        macs.sort_by_cached_key(|mac| mac.name.to_ascii_lowercase());
        self.hub.read_error = None;
        self.hub.macs = Some(macs);
        let refreshes = std::mem::take(&mut self.hub.refreshes);

        let hub = &mut self.hub;
        let macs = hub.macs.as_deref().unwrap_or_default();
        let find = |name: &str| macs.iter().find(|mac| mac.name == name);
        hub.inventories
            .retain(|name, _| find(name).is_some_and(macs::serves_any));
        hub.owed.retain(|name| find(name).is_some());
        if refreshes {
            let new = |mac: &&OrbitFleetNode| {
                let known = hub.inventories.get(&mac.name);
                known.is_none_or(|known| known.platforms != served(mac))
            };
            hub.owed
                .extend(macs.iter().filter(new).map(|mac| mac.name.clone()));
        }
        hub.refused.retain(|name, _| find(name).is_some());
        hub.tools.retain(|name, _| find(name).is_some());
        if hub.menu.as_deref().is_some_and(|name| find(name).is_none()) {
            hub.menu = None;
        }
        // Once installed, or with the Mac away or its switch off, there is nothing left to explain.
        if let Page::Need { node, need } = &hub.page
            && !find(node).is_some_and(|mac| macs::needs(mac).contains(need))
        {
            hub.page = Page::List;
        }
        let mut closed = Vec::new();
        hub.open.retain(|owner, open| {
            let keeps = find(&open.node).is_some_and(|mac| mac.devices_enabled);
            if keeps {
                open.confirmed &=
                    find(&open.node).is_some_and(|mac| macs::serves(mac, open.device.platform));
            } else {
                closed.push((
                    owner.clone(),
                    format!("Simulators are off on {}.", open.node),
                ));
            }
            keeps
        });
        hub.notices.extend(closed);

        self.sync_screens(cx);
        self.load_inventories(false, cx);
        if refreshes && self.hub.fleet.refused {
            self.read_tools(cx);
        } else {
            self.load_tools(cx);
        }
        // The Mac was away for the stream but not for the registry in between.
        if matches!(self.stream_status, StreamStatus::Offline(_)) {
            self.stop_stream_session(cx);
        }
        self.sync_stream_session(cx);
        self.sync_event_log_stream(cx);
    }

    /// The screens to open: every ready Mac but this one, and the VMs. A Mac whose Screen is on and away for now, asleep
    /// or restarting, is not one to open, and a thread that has it open keeps it.
    fn sync_screens(&mut self, cx: &mut Context<'_, Self>) {
        let hub = &self.hub;
        let mut screens: Vec<ScreenTarget> = Vec::new();
        let away = hub
            .macs()
            .iter()
            .filter(|mac| mac.remote_control_enabled && !macs::screen_ready(mac))
            .map(|mac| {
                let why = if mac.online {
                    format!("waiting for {}", mac.name)
                } else {
                    format!("{} is offline", mac.name)
                };
                (format!("node:{}", mac.name), why)
            })
            .collect();
        if let Some(client) = &hub.fleet.hub {
            let current = hub.fleet.current_node.as_deref();
            let runtime = conn_ui::RT.handle();
            screens.extend(
                hub.macs()
                    .iter()
                    .filter(|mac| !hub.is_local(&mac.name))
                    .filter_map(|mac| ScreenTarget::hub_host(mac, current, client, runtime)),
            );
        }
        screens.extend(hub.fleet.vms.iter().cloned().map(ScreenTarget::from));
        self.set_screens(screens, &away, cx);
    }

    /// Reads the node registry, unless the Hub refused this device.
    pub(super) fn read_macs(&mut self, cx: &mut Context<'_, Self>) {
        if !self.hub.fleet.refused {
            self.ask_for_macs(cx);
        } else if self.hub.macs.is_none() {
            self.hub.read_error = Some(REFUSED.to_owned());
        }
    }

    /// Reads the node registry, which needs neither a connected server nor a VM.
    fn ask_for_macs(&mut self, cx: &mut Context<'_, Self>) {
        let Some(client) = self.hub.fleet.hub.clone() else {
            return;
        };
        self.hub.read += 1;
        self.hub.reading = true;
        let read = self.hub.read;
        let local = self.hub.fleet.local_node.clone();
        let nodes = conn_ui::RT.spawn(async move { client.list_nodes(local.as_deref()).await });
        cx.spawn(async move |this, cx| {
            let nodes = nodes.await;
            let _ = this.update(cx, |panel, cx| {
                if panel.hub.read != read {
                    return;
                }
                panel.hub.reading = false;
                match nodes {
                    Ok(Ok(fleet)) => panel.apply_nodes(fleet.registry_nodes, cx),
                    _ => {
                        panel.hub.read_error = Some("Could not read the Macs from the Hub.".into())
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Refresh: the registry, the VMs and every Mac's devices. After a refusal the app reads the registry, as it asks for
    /// access with it.
    pub(super) fn refresh(&mut self, cx: &mut Context<'_, Self>) {
        cx.emit(super::RefreshVirtualMachines);
        self.hub.refreshes = true;
        let hub = &mut self.hub;
        let reads = |name: &str| hub.inventories.get(name).is_some_and(|known| known.loading);
        let macs = hub.macs.iter().flatten().map(|mac| &mac.name);
        hub.owed.extend(macs.filter(|name| !reads(name)).cloned());
        self.read_macs(cx);
        self.load_inventories(true, cx);
        cx.notify();
    }

    /// Reads the devices of each Mac that serves some, while the panel shows. `again` also reads those already known.
    /// After a refusal it reads only what the user's own action is [owed](FleetState::owed).
    pub(super) fn load_inventories(&mut self, again: bool, cx: &mut Context<'_, Self>) {
        if !self.visible {
            return;
        }
        let refused = self.hub.fleet.refused;
        let wanted: Vec<(String, [bool; 2])> = self
            .hub
            .macs()
            .iter()
            .map(|mac| (mac.name.clone(), served(mac)))
            .filter(|(name, platforms)| {
                platforms.contains(&true)
                    && (self.hub.owed.contains(name)
                        || (!refused
                            && self.hub.inventories.get(name).is_none_or(|known| {
                                known.platforms != *platforms || (again && !known.loading)
                            })))
            })
            .collect();
        for (name, platforms) in wanted {
            self.load_inventory(name, platforms, cx);
        }
    }

    fn load_inventory(&mut self, node: String, platforms: [bool; 2], cx: &mut Context<'_, Self>) {
        let Some(source) = self.source(&node) else {
            return;
        };
        self.hub.owed.remove(&node);
        self.hub.inventory_reads += 1;
        let generation = self.hub.inventory_reads;
        let inventory = self.hub.inventories.entry(node.clone()).or_default();
        inventory.platforms = platforms;
        inventory.generation = generation;
        inventory.loading = true;
        let devices = conn_ui::RT.spawn(async move { inventory_of(&source).await });
        cx.spawn(async move |this, cx| {
            let devices = devices.await;
            let _ = this.update(cx, |panel, cx| {
                let Some(inventory) = panel
                    .hub
                    .inventories
                    .get_mut(&node)
                    .filter(|inventory| inventory.generation == generation)
                else {
                    return;
                };
                inventory.loading = false;
                let devices = devices.unwrap_or_else(|_| {
                    let text = "The Mac's devices were not read.";
                    Err(Failure::Stop(text.to_owned()))
                });
                panel.apply_list(&node, devices, cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Shows what a start left on the Mac: from the list it read, else from the one read it is owed now. An older read on
    /// its way knows less and is dropped.
    fn settle_start(&mut self, node: &str, listed: Listed, cx: &mut Context<'_, Self>) {
        let listed = match listed {
            Listed::Unchanged => return,
            Listed::Unread => return self.reload_inventory(node, cx),
            Listed::Read(listed) => listed,
        };
        let Some(inventory) = self.hub.inventories.get_mut(node) else {
            return;
        };
        if listed.is_ok() {
            self.hub.inventory_reads += 1;
            inventory.generation = self.hub.inventory_reads;
            inventory.loading = false;
        } else if inventory.loading {
            // The other read may still answer.
            return;
        }
        self.apply_list(node, listed, cx);
        cx.notify();
    }

    /// Shows what the Mac `node` answered to the newest read of its list.
    fn apply_list(
        &mut self,
        node: &str,
        listed: Result<Vec<RelayDevice>, Failure>,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(inventory) = self.hub.inventories.get_mut(node) else {
            return;
        };
        match listed {
            Ok(devices) => {
                inventory.error = None;
                inventory.devices = Some(devices);
                self.confirm_open_devices(node, cx);
            }
            Err(failure) => {
                inventory.error = Some(failure.into_text());
                // A Reconnect that waited for this list is over.
                if self.open_device().is_some_and(|open| open.node == node) {
                    self.hub.connects = false;
                }
            }
        }
    }

    /// Holds the open devices of `node` against its new list. Only the same device stays open ([`macs::running_as`]): an
    /// emulator under the ID it has now, and neither another one on its port nor another simulator of its model.
    fn confirm_open_devices(&mut self, node: &str, cx: &mut Context<'_, Self>) {
        let hub = &mut self.hub;
        let Some(devices) = hub
            .inventories
            .get(node)
            .and_then(|inventory| inventory.devices.as_ref())
        else {
            return;
        };
        let mut closed = Vec::new();
        hub.open.retain(|owner, open| {
            if open.node != node {
                return true;
            }
            let known = &open.device;
            let found = macs::running_as(devices, known.platform, &known.id, &known.name).cloned();
            if let Some(device) = found {
                open.device = device;
                open.confirmed = true;
                return true;
            }
            closed.push((
                owner.clone(),
                format!("{} is not running on {node} any more.", open.device.name),
            ));
            false
        });
        hub.notices.extend(closed);
        self.sync_stream_session(cx);
        self.sync_event_log_stream(cx);
    }

    /// The open device's stream found it gone from its ID: the Mac's list says where it is now, or that it stopped.
    pub(super) fn open_device_moved(&mut self, cx: &mut Context<'_, Self>) {
        let owner = self.owner();
        if let Some(open) = self.hub.open.get_mut(&owner) {
            open.confirmed = false;
            let node = open.node.clone();
            if !self.hub.fleet.refused {
                self.reload_inventory(&node, cx);
            }
        }
    }

    /// Reads `node`'s devices again after the user changed them: now, or once the panel shows. An older read on its way is
    /// not waited for: it may know less.
    fn reload_inventory(&mut self, node: &str, cx: &mut Context<'_, Self>) {
        self.hub.owed.insert(node.to_owned());
        self.load_inventories(false, cx);
    }

    /// Reads the Hub's Tool records of the Macs whose setup or versions show, and again while one sets itself up.
    pub(super) fn load_tools(&mut self, cx: &mut Context<'_, Self>) {
        if !self.visible || self.hub.fleet.refused {
            return;
        }
        if self.hub.fleet.hub.is_some()
            && self
                .hub
                .macs()
                .iter()
                .any(|mac| macs::setup(mac, None).is_some())
        {
            self.poll_tools(cx);
        }
        self.read_tools(cx);
    }

    /// Reads those Tool records once.
    fn read_tools(&mut self, cx: &mut Context<'_, Self>) {
        if !self.visible {
            return;
        }
        let Some(client) = self.hub.fleet.hub.clone() else {
            return;
        };
        let sets_up = |mac: &&OrbitFleetNode| macs::setup(mac, None).is_some();
        let manages = self.hub.page == Page::Manage;
        let names: Vec<String> = self
            .hub
            .macs()
            .iter()
            .filter(|mac| sets_up(mac) || (manages && mac.devices_enabled))
            .map(|mac| mac.name.clone())
            .collect();
        for node in names {
            let client = client.clone();
            let asked = node.clone();
            let tools = conn_ui::RT.spawn(async move { client.node_tools(&asked).await });
            cx.spawn(async move |this, cx| {
                // Without the records the status says less, and nothing depends on them.
                let Ok(Ok(tools)) = tools.await else { return };
                let _ = this.update(cx, |panel, cx| {
                    if panel.hub.mac(&node).is_some() {
                        panel.hub.tools.insert(node, tools);
                        cx.notify();
                    }
                });
            })
            .detach();
        }
    }

    /// Reads the Tool records again shortly, once, if a Mac still sets itself up then.
    fn poll_tools(&mut self, cx: &mut Context<'_, Self>) {
        if std::mem::replace(&mut self.hub.polls_tools, true) {
            return;
        }
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SETUP_POLL).await;
            let _ = this.update(cx, |panel, cx| {
                panel.hub.polls_tools = false;
                panel.load_tools(cx);
            });
        })
        .detach();
    }

    pub(super) fn show_page(&mut self, page: Page, cx: &mut Context<'_, Self>) {
        self.hub.page = page;
        self.hub.menu = None;
        self.load_tools(cx);
        cx.notify();
    }

    pub(super) fn toggle_mac_menu(&mut self, node: &str, cx: &mut Context<'_, Self>) {
        self.hub.menu = (self.hub.menu.as_deref() != Some(node)).then(|| node.to_owned());
        cx.notify();
    }

    /// Asks the Hub to change `node`'s switches. They keep showing what the Hub holds until it answers.
    pub(super) fn write_switches(
        &mut self,
        node: &str,
        mut switches: NodeSwitches,
        cx: &mut Context<'_, Self>,
    ) {
        self.hub.menu = None;
        if self.hub.writing.contains_key(node) {
            return;
        }
        let Some(client) = self.hub.fleet.hub.clone() else {
            return;
        };
        // Agents use nothing but simulators. Turning these on again must not let agents back in unasked.
        if switches.devices == Some(false) {
            switches.devices_allow_agents = Some(false);
        }
        let node = node.to_owned();
        self.hub.refused.remove(&node);
        self.hub.writing.insert(node.clone(), switches);
        cx.notify();
        let asked = node.clone();
        let answer =
            conn_ui::RT.spawn(async move { client.update_node_switches(&asked, switches).await });
        cx.spawn(async move |this, cx| {
            let answer = answer.await;
            let _ = this.update(cx, |panel, cx| {
                panel.hub.writing.remove(&node);
                match answer {
                    Ok(Ok(record)) => {
                        panel.hub.owed.insert(node.clone());
                        let mut macs = panel.hub.macs().to_vec();
                        if let Some(mac) = macs.iter_mut().find(|mac| mac.name == node) {
                            *mac = record;
                        }
                        panel.hub.read += 1;
                        panel.apply_nodes(macs, cx);
                    }
                    Ok(Err(error)) => {
                        panel
                            .hub
                            .refused
                            .insert(node.clone(), refusal(&node, &error));
                    }
                    Err(_) => {
                        let text = "The change was not sent.".to_owned();
                        panel.hub.refused.insert(node, text);
                    }
                }
                // What the Hub holds now, also when its answer was lost.
                panel.ask_for_macs(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Opens a running device in the shown thread, or starts a stopped one first.
    pub(super) fn select_device(
        &mut self,
        node: &str,
        device: RelayDevice,
        cx: &mut Context<'_, Self>,
    ) {
        let owner = self.owner();
        self.hub.notices.remove(&owner);
        self.hub.menu = None;
        if device.platform == DevicePlatform::Android && device.running && device.name == device.id
        {
            let notice = format!(
                "{node} could not read which emulator {} is, so it is not opened.",
                device.id
            );
            self.hub.notices.insert(owner, notice);
            cx.notify();
            return;
        }
        let open = OpenDevice {
            node: node.to_owned(),
            confirmed: device.running,
            device,
        };
        if open.confirmed {
            self.hub.open.insert(owner, open);
            self.hub.connects = true;
            self.sync_stream_session(cx);
            cx.notify();
            return;
        }
        let Some(source) = self.source(node) else {
            return;
        };
        self.hub.starting.insert(owner.clone(), open.clone());
        cx.notify();
        let device = open.device.clone();
        let started = conn_ui::RT.spawn(async move { start_device(&source, &device).await });
        cx.spawn(async move |this, cx| {
            let started = started.await;
            let _ = this.update(cx, |panel, cx| {
                // Unless the thread went back, or started another one. The device may run all the same.
                let waits = panel.hub.starting.get(&owner) == Some(&open);
                if waits {
                    panel.hub.starting.remove(&owner);
                }
                let Ok(Started { device, listed }) = started else {
                    panel.settle_start(&open.node, Listed::Unread, cx);
                    cx.notify();
                    return;
                };
                if !waits {
                    panel.settle_start(&open.node, listed, cx);
                    return;
                }
                match device {
                    Ok(device) => {
                        let open = OpenDevice {
                            device,
                            confirmed: true,
                            ..open
                        };
                        let node = open.node.clone();
                        // Another thread's device is not what was started.
                        panel.hub.connects |= panel.visible && panel.owner() == owner;
                        panel.hub.open.insert(owner, open);
                        panel.settle_start(&node, listed, cx);
                        panel.sync_stream_session(cx);
                    }
                    Err(failure) => {
                        let text = failure.into_text();
                        let name = &open.device.name;
                        let notice = format!("Could not start {name} on {}: {text}", open.node);
                        panel.hub.notices.insert(owner, notice);
                        panel.settle_start(&open.node, listed, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Powers `device` off on its Mac. It goes for everyone who uses it, so a thread that has it open returns to the list.
    pub(super) fn power_off(
        &mut self,
        node: &str,
        device: &RelayDevice,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(source) = self.source(node) else {
            return;
        };
        let stopping = (node.to_owned(), device.id.clone());
        if !self.hub.stopping.insert(stopping.clone()) {
            return;
        }
        let owner = self.owner();
        self.hub.notices.remove(&owner);
        if self
            .open_device()
            .is_some_and(|open| open.node == node && open.device.id == device.id)
        {
            self.return_to_list(cx);
        }
        cx.notify();
        let (id, name) = (device.id.clone(), device.name.clone());
        let stopped = conn_ui::RT.spawn(async move {
            let access = source.access(DeviceAccess::Operate).await?;
            shutdown_device(access, &id, &name)
                .await
                .map_err(Failure::from)
        });
        let name = device.name.clone();
        cx.spawn(async move |this, cx| {
            let stopped = stopped.await;
            let _ = this.update(cx, |panel, cx| {
                panel.hub.stopping.remove(&stopping);
                let node = &stopping.0;
                if let Ok(Err(failure)) = stopped {
                    let text = failure.into_text();
                    let notice = format!("Could not power off {name} on {node}: {text}");
                    panel.hub.notices.insert(owner, notice);
                }
                // What runs now, also when the answer was lost.
                panel.reload_inventory(node, cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Back to the list. The device keeps running, and other threads keep theirs.
    pub(super) fn return_to_list(&mut self, cx: &mut Context<'_, Self>) {
        let owner = self.owner();
        self.hub.open.remove(&owner);
        self.hub.starting.remove(&owner);
        self.hub.connects = false;
        self.workspace_menu = None;
        self.tools_open = false;
        self.sync_stream_session(cx);
        self.sync_event_log_stream(cx);
        self.load_inventories(true, cx);
        cx.notify();
    }

    /// Brings `app_id` to the front of the open device.
    pub(super) fn launch_app(&mut self, app_id: String, cx: &mut Context<'_, Self>) {
        let Some(open) = self.open_device().cloned().filter(|open| open.confirmed) else {
            return;
        };
        let Some(source) = self.source(&open.node).filter(|_| !self.launching) else {
            return;
        };
        self.launching = true;
        self.launch_error = None;
        cx.notify();
        let key = open.key();
        let launched = conn_ui::RT.spawn(async move {
            source.verify(&key).await?;
            let access = source.access(DeviceAccess::Operate).await?;
            launch_app(access, &key.device_id, &app_id)
                .await
                .map_err(Failure::from)
        });
        cx.spawn(async move |this, cx| {
            let launched = launched.await;
            let _ = this.update(cx, |panel, cx| {
                panel.launching = false;
                if panel
                    .open_device()
                    .is_some_and(|now| now.key() == open.key())
                {
                    panel.launch_error = match launched {
                        Ok(Ok(())) => None,
                        Ok(Err(failure)) => Some(failure.into_text()),
                        Err(_) => Some("The app was not launched.".to_owned()),
                    };
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Forgets the device of a deleted thread.
    pub(super) fn forget_device(&mut self, owner: &Owner) {
        self.hub.open.remove(owner);
        self.hub.starting.remove(owner);
        self.hub.notices.remove(owner);
    }

    /// Why the open device shows no picture before its stream even starts, or `None` when it may stream.
    pub(super) fn waits_for_mac(&self) -> Option<StreamStatus> {
        let open = self.open_device()?;
        if open.confirmed {
            return None;
        }
        let node = &open.node;
        let mac = self.hub.mac(node)?;
        if !mac.online {
            return Some(StreamStatus::Offline(offline_text(node)));
        }
        let inventory = self.hub.inventories.get(node);
        let error = inventory.and_then(|inventory| inventory.error.clone());
        let reads = inventory.is_some_and(|inventory| inventory.loading);
        Some(match error {
            Some(error) => StreamStatus::Error(error),
            None if self.hub.fleet.refused && !reads => {
                StreamStatus::Error(REFUSED_STREAM.to_owned())
            }
            None if macs::serves(mac, open.device.platform) => {
                StreamStatus::Connecting(Some(format!("Finding it on {node}…")))
            }
            None => StreamStatus::Connecting(Some(format!(
                "Waiting for {} on {node}…",
                macs::platform_name(open.device.platform)
            ))),
        })
    }

    /// Reconnect: the stream, or the Mac's list when the device waits for that.
    pub(super) fn reconnect_device(&mut self, cx: &mut Context<'_, Self>) {
        if self.waits_for_mac().is_some() {
            let node = self.open_device().map(|open| open.node.clone());
            self.hub.owed.extend(node);
            self.load_inventories(true, cx);
        }
        self.hub.connects = true;
        self.stop_stream_session(cx);
        self.sync_stream_session(cx);
        cx.notify();
    }
}

/// Lists the Mac's devices. After a refusal this is one attempt, also when the refusal comes between two.
async fn inventory_of(source: &DeviceSource) -> Result<Vec<RelayDevice>, Failure> {
    // The Mac refuses tokens in the first seconds after Simulators went on. Later attempts carry new ones.
    let mut attempts = 0;
    loop {
        let access = source.access(DeviceAccess::Read).await?;
        let answer = list_devices(access).await.map_err(Failure::from);
        if !matches!(answer, Err(Failure::Retry(_)))
            || attempts == LIST_RETRIES
            || source.is_refused()
        {
            return answer;
        }
        attempts += 1;
        tokio::time::sleep(LIST_RETRY * attempts).await;
        if source.is_refused() {
            return answer;
        }
    }
}

/// What came of a start.
#[derive(Debug)]
pub(super) struct Started {
    /// The device as the Mac lists it now: an emulator runs under another ID.
    pub(super) device: Result<RelayDevice, Failure>,
    pub(super) listed: Listed,
}

/// What a start knows of the Mac's list afterwards.
#[derive(Debug)]
pub(super) enum Listed {
    /// The Mac was never asked to start anything.
    Unchanged,
    /// The start failed on the Mac, which may be after the boot: only a list can tell.
    Unread,
    /// The list from after the boot, or why it did not come. It is not read again.
    Read(Result<Vec<RelayDevice>, Failure>),
}

/// Starts a stopped device and reads the Mac's list once it runs.
pub(super) async fn start_device(source: &DeviceSource, device: &RelayDevice) -> Started {
    let failed = |failure, listed| Started {
        device: Err(failure),
        listed,
    };
    let access = match source.access(DeviceAccess::Operate).await {
        Ok(access) => access,
        Err(failure) => return failed(failure, Listed::Unchanged),
    };
    if let Err(error) = open_device(access, &device.id, true).await {
        return failed(error.into(), Listed::Unread);
    }
    let listed = inventory_of(source).await;
    let running = listed.as_ref().map_err(Clone::clone).and_then(|devices| {
        macs::running_as(devices, device.platform, &device.id, &device.name)
            .cloned()
            .ok_or_else(|| Failure::Stop("The Mac does not list it as running.".to_owned()))
    });
    Started {
        device: running,
        listed: Listed::Read(listed),
    }
}
