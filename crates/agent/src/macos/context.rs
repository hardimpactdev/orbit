//! What the macOS agent knows about its Mac: the context that the orders ([`super::orders`]), the calls ([`super::calls`]) and
//! the state reports share, whatever brings them.

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use orbit_agent::bus::HubOrigin;
use orbit_agent::lane::HubKey;
use orbit_agent::package_evidence;
use orbit_agent_tools::agent_install::{self, launchd};
use orbit_proto::state::NodeState;
use tokio::sync::Notify;

use super::clones::vmpal_run_as;
use super::sync::MacSync;
use super::wireguard::WireGuardManager;
use super::{host, scaleset, vmpal};

// The Mac has no Linux runtime inventory. Report only problems with its own Conn Server.
fn conn_server_observation() -> Option<orbit_proto::conn_server::ConnServerObservation> {
    use orbit_proto::conn_server::{ConnServerInstall, ConnServerObservation};
    orbit_agent::conn_guest::register::problem().map(|problem| ConnServerObservation {
        problem: Some(problem),
        host: None,
        provider_cli_pending: false,
        install: ConnServerInstall::Unknown,
        active: None,
        instances: BTreeMap::new(),
    })
}

/// Reads a Mac's LAN addresses.
pub(crate) type LanAddresses = Box<dyn Fn() -> Vec<Ipv4Addr> + Send + Sync>;

/// Scans the Tool Managers of `primary_user` for what they have installed.
type ToolScan = Box<dyn Fn(Option<&str>) -> Result<host::FullToolScan, String> + Send + Sync>;
/// Reads the version of each Orbit app on disk, given the state folder and the primary user.
type OrbitAppScan = Box<dyn Fn(&Path, Option<&str>) -> BTreeMap<String, String> + Send + Sync>;
/// Reads the provider CLIs of the Mac's Conn Server, given the primary user and the state folder.
type ProviderCliScan =
    Box<dyn Fn(Option<&str>, &Path) -> Option<orbit_proto::provider_cli::Report> + Send + Sync>;

/// How `node.doctor`, `tool.scan` and the state reports read what is installed on this Mac: [`HostScans::live`], except in a
/// test that controls it.
pub(crate) struct HostScans {
    pub(crate) tools: ToolScan,
    pub(crate) orbit_apps: OrbitAppScan,
    pub(crate) provider_clis: ProviderCliScan,
    /// Where Homebrew can be, which keeps a receipt of each package.
    pub(crate) brew_prefixes: Vec<PathBuf>,
}

impl HostScans {
    /// The scans of the host itself.
    pub(crate) fn live() -> Self {
        Self {
            tools: Box::new(|user| host::scan_all_tools(user, host::ScanMode::LocalOnly)),
            orbit_apps: Box::new(super::app_scan::scan_installed_orbit_apps),
            provider_clis: Box::new(super::providers::report),
            brew_prefixes: package_evidence::MAC_BREW_PREFIXES
                .map(PathBuf::from)
                .to_vec(),
        }
    }
}

pub struct MacContext {
    /// What the Hub calls the node in the orders that name it.
    pub node: String,
    /// Who the agent is on NATS and to the other nodes ([`orbit_agent::identity`]).
    pub wire: String,
    pub state_dir: String,
    /// The Hub's public key this Mac pinned. An order may pin the first one.
    pub(crate) hub_key: HubKey,
    /// The Hub's HTTP origin that `config.json` holds ([`super::config::SavedConfig::hub_origin`]). An order may replace it.
    pub(crate) hub_origin: HubOrigin,
    pub primary_user: Option<String>,
    pub started_at: DateTime<Utc>,
    pub sync: Arc<MacSync>,
    /// The agent Tool's version: the active version under `/opt/orbit-agent` (`live` or legacy).
    pub runtime_version: Option<String>,
    /// True only while running from a transient legacy `/opt/orbit-agent/<version>/bin/orbit-agent`
    /// path awaiting second-step fixed-path activation into `/opt/orbit-agent/live/bin/orbit-agent`.
    pub awaiting_fixed_path: bool,
    /// The private routes that publish the clones' Conn Servers on the node's Orbit address.
    pub(crate) routes: Arc<vmpal::Routes>,
    pub(crate) remote_control: Arc<super::host_remote_control::Supervisor>,
    /// The Remote Control Terminal. The bus connection's events reach it before anything else.
    pub(super) terminal: Arc<super::remote_control_terminal::Terminal>,
    /// The simulator and emulator tools in the console user's session.
    pub(crate) devices: Arc<super::devices::Supervisor>,
    /// The clones' state links: whether each VM runs, its address and its Remote Control status.
    pub(crate) links: Arc<vmpal::Links>,
    /// Host-wide native macOS CI Scale Set runner (disabled by default; explicit opt-in on `nick` only).
    pub(crate) scaleset: Arc<scaleset::NativeRunner>,
    /// In-process WireGuard tunnel manager for the node's imported profile and dynamic Cluster LAN peers.
    pub wireguard: WireGuardManager,
    /// Notified after `node.wireguard_lan_peers` so the event-driven controller arms its one-shot settle deadline.
    pub lan_peers_trigger: Arc<Notify>,
    /// Reads the LAN addresses this Mac reports: [`super::lan_peers::current_lan_addresses`], except in a test that controls them.
    pub(crate) lan_addresses: LanAddresses,
    /// Reads what is installed on this Mac.
    pub(crate) scans: HostScans,
}

impl MacContext {
    /// What this Mac reports about its provider CLIs. An agent not yet at its fixed path reports none.
    fn provider_clis(&self) -> Option<orbit_proto::provider_cli::Report> {
        if self.awaiting_fixed_path {
            return None;
        }
        (self.scans.provider_clis)(self.primary_user.as_deref(), Path::new(&self.state_dir))
    }

    /// Where the agent Tool lives on this Mac.
    pub(super) fn agent_node(&self) -> agent_install::Node {
        launchd::node(Path::new(&self.state_dir))
    }
}

impl MacContext {
    /// What this Mac's policy files allow, that the agent keeps the Hub's origin, and the orders for the devices and the
    /// Terminal. An agent not yet at its fixed path is about to be replaced: it installs no Tools and takes neither order.
    fn local_capabilities(&self) -> super::policy_config::LocalNodeCapabilities {
        let mut local =
            super::policy_config::discover_local_capabilities(Path::new(&self.state_dir));
        local
            .capabilities
            .push(orbit_proto::HUB_URL_CAPABILITY.to_owned());
        if !self.awaiting_fixed_path {
            local.capabilities.extend([
                orbit_proto::DEVICES_CONVERGE_CAPABILITY.to_owned(),
                orbit_proto::REMOTE_CONTROL_TERMINAL_CONVERGE_CAPABILITY.to_owned(),
            ]);
        }
        local
    }

    pub fn build_node_state(&self) -> NodeState {
        let user = self.primary_user.as_deref();
        let scan = if self.awaiting_fixed_path {
            host::FullToolScan::default()
        } else {
            (self.scans.tools)(user).unwrap_or_default()
        };
        let mut tools: BTreeMap<String, BTreeMap<String, String>> = scan
            .observed_managers
            .into_iter()
            .map(|mgr| (mgr, BTreeMap::new()))
            .collect();
        for (mgr, pkgs) in host::tools_for_node_state(&scan.items) {
            tools.insert(mgr, pkgs);
        }
        let mut orbit_tools = BTreeMap::new();
        if let Some(version) = &self.runtime_version {
            orbit_tools.insert(agent_install::PACKAGE.into(), version.clone());
        }
        let mut local_caps = self.local_capabilities();
        if !self.awaiting_fixed_path {
            for (pkg, version) in (self.scans.orbit_apps)(Path::new(&self.state_dir), user) {
                if pkg != agent_install::PACKAGE {
                    orbit_tools.insert(pkg, version);
                }
            }
            local_caps
                .capabilities
                .push(orbit_proto::MACOS_APP_INSTALL_DRIFT_SCAN_CAPABILITY.to_owned());
            tools.insert(agent_install::ORBIT_MANAGER.into(), orbit_tools);
        } else if !orbit_tools.is_empty() {
            tools.insert(agent_install::ORBIT_MANAGER.into(), orbit_tools);
        }
        let tool_names = host::tool_names_for_node_state(&scan.items);
        let packages = scan.packages;
        let (tool_updates, tool_updates_checked_at) = self.sync.cached_updates();
        let templates = if self.awaiting_fixed_path {
            None
        } else {
            self.vm_templates()
        };
        let (vm_templates, running_vm_templates, vm_template_clis) = templates.map_or_else(
            || (Vec::new(), Vec::new(), None),
            |templates| (templates.names, templates.running, Some(templates.verified)),
        );
        let terminal = self.terminal.report();
        NodeState {
            apt_auto_upgrades_disabled: None,
            fleet_root_ca_sha256: None,
            reboot_required: false,
            kernel: None,
            time: None,
            dns: None,
            node: self.wire.clone(),
            observed_at: Utc::now(),
            roles: BTreeMap::new(),
            tools,
            tool_names,
            tool_updates,
            tool_updates_checked_at,
            packages,
            settings: String::new(),
            reserved: BTreeMap::new(),
            apt_repositories: BTreeMap::new(),
            role_settings: self.remote_control.digest(),
            runtimes: None,
            development_mail: None,
            conn_server: None,
            conn_server_observation: conn_server_observation(),
            provider_clis: self.provider_clis(),
            pki: None,
            bridge_address: None,
            firewall: None,
            wireguard_peer: None,
            wireguard: self.wireguard.observe(),
            broker: None,
            dns_resolution: None,
            instance_power: BTreeMap::new(),
            remote_control: self.remote_control.status(),
            vm_observations: self.links.observations(),
            devices: self.devices.platforms(),
            device_settings: self.devices.digest(),
            remote_control_terminal: terminal.status,
            remote_control_terminal_digest: terminal.digest,
            vm_templates,
            database_sizes: None,
            running_vm_templates,
            vm_template_clis,
            lan_addresses: (self.lan_addresses)(),
            agent: None,
            boot_id: None,
            seq: 0,
            extra_capabilities: local_caps.capabilities,
            apple_signing_team_id: local_caps.apple_signing_team_id,
            apple_signing_targets: local_caps.apple_signing_targets,
            app_install_targets: local_caps.app_install_targets,
            ios_delivery_targets: local_caps.ios_delivery_targets,
        }
    }

    /// Refreshes the fast in-process network fields (`observed_at`, `lan_addresses`, `wireguard`)
    /// on a cached [`NodeState`] so network-change events are published straight away
    /// without waiting on package-manager or VMPal scans.
    ///
    /// When `report` advertises [`orbit_proto::MACOS_APP_INSTALL_DRIFT_SCAN_CAPABILITY`], also
    /// refreshes `report.tools["orbit"]` via the fast read-only `/Applications` scan so a network
    /// event right after `macos.app_install` never publishes stale `tools["orbit"]` with a newer
    /// `observed_at`.
    pub fn refresh_network_state(&self, report: &mut NodeState) {
        let user_apps = self
            .primary_user
            .as_deref()
            .filter(|u| !u.is_empty() && !u.contains('/') && *u != "." && *u != "..")
            .map(|u| PathBuf::from("/Users").join(u).join("Applications"));
        self.refresh_network_state_with_apps(
            report,
            Path::new("/Applications"),
            user_apps.as_deref(),
        );
    }

    fn refresh_network_state_with_apps(
        &self,
        report: &mut NodeState,
        system_apps_dir: &Path,
        user_apps_dir: Option<&Path>,
    ) {
        report.observed_at = Utc::now();
        report.conn_server_observation = conn_server_observation();
        report.remote_control = self.remote_control.status();
        report.role_settings = self.remote_control.digest();
        report.devices = self.devices.platforms();
        report.device_settings = self.devices.digest();
        let terminal = self.terminal.report();
        report.remote_control_terminal = terminal.status;
        report.remote_control_terminal_digest = terminal.digest;
        report.lan_addresses = (self.lan_addresses)();
        report.wireguard = self.wireguard.observe();
        if !self.awaiting_fixed_path
            && report
                .extra_capabilities
                .iter()
                .any(|cap| cap == orbit_proto::MACOS_APP_INSTALL_DRIFT_SCAN_CAPABILITY)
        {
            let policy = super::policy_config::load_app_install(Path::new(&self.state_dir))
                .ok()
                .flatten();
            let scanned = super::app_scan::scan_installed_orbit_apps_in(
                Path::new(&self.state_dir),
                system_apps_dir,
                user_apps_dir,
                policy.as_ref(),
            );
            let mut orbit_tools = BTreeMap::new();
            if let Some(version) = &self.runtime_version {
                orbit_tools.insert(agent_install::PACKAGE.into(), version.clone());
            } else if let Some(existing_agent) = report
                .tools
                .get(agent_install::ORBIT_MANAGER)
                .and_then(|m| m.get(agent_install::PACKAGE))
                .cloned()
            {
                orbit_tools.insert(agent_install::PACKAGE.into(), existing_agent);
            }
            for (pkg, version) in scanned {
                if pkg != agent_install::PACKAGE {
                    orbit_tools.insert(pkg, version);
                }
            }
            report
                .tools
                .insert(agent_install::ORBIT_MANAGER.into(), orbit_tools);
        }
    }

    /// Builds a minimal in-process [`NodeState`] (without spawning package-manager or VMPal scans)
    /// for publishing an immediate `network_changed` event if it arrives before the first full
    /// scan completes.
    pub fn fast_baseline_node_state(&self) -> NodeState {
        let mut tools = BTreeMap::new();
        if let Some(version) = &self.runtime_version {
            let agent_entry = BTreeMap::from([(agent_install::PACKAGE.into(), version.clone())]);
            tools.insert(agent_install::ORBIT_MANAGER.into(), agent_entry);
        }
        let local_caps = self.local_capabilities();
        let terminal = self.terminal.report();
        NodeState {
            apt_auto_upgrades_disabled: None,
            fleet_root_ca_sha256: None,
            reboot_required: false,
            kernel: None,
            time: None,
            dns: None,
            node: self.wire.clone(),
            observed_at: Utc::now(),
            roles: BTreeMap::new(),
            tools,
            tool_names: BTreeMap::new(),
            tool_updates: BTreeMap::new(),
            tool_updates_checked_at: None,
            packages: Default::default(),
            settings: String::new(),
            reserved: BTreeMap::new(),
            apt_repositories: BTreeMap::new(),
            role_settings: self.remote_control.digest(),
            runtimes: None,
            development_mail: None,
            conn_server: None,
            conn_server_observation: conn_server_observation(),
            provider_clis: self.provider_clis(),
            pki: None,
            bridge_address: None,
            firewall: None,
            wireguard_peer: None,
            wireguard: None,
            broker: None,
            dns_resolution: None,
            instance_power: BTreeMap::new(),
            remote_control: self.remote_control.status(),
            vm_observations: self.links.observations(),
            devices: self.devices.platforms(),
            device_settings: self.devices.digest(),
            remote_control_terminal: terminal.status,
            remote_control_terminal_digest: terminal.digest,
            vm_templates: Vec::new(),
            database_sizes: None,
            running_vm_templates: Vec::new(),
            // Not read yet, which must not look like a Mac that holds no template.
            vm_template_clis: None,
            lan_addresses: Vec::new(),
            agent: None,
            boot_id: None,
            seq: 0,
            extra_capabilities: local_caps.capabilities,
            apple_signing_team_id: local_caps.apple_signing_team_id,
            apple_signing_targets: local_caps.apple_signing_targets,
            app_install_targets: local_caps.app_install_targets,
            ios_delivery_targets: local_caps.ios_delivery_targets,
        }
    }

    /// The sealed VM templates VMPal holds; empty when VMPal is missing. `None` when its list cannot be read within its
    /// short limit, or the agent shuts down: the Mac may hold any template then.
    fn vm_templates(&self) -> Option<vmpal::Templates> {
        if !vmpal::installed() {
            tracing::debug!("VMPal is not installed; the node state lists no VM templates");
            return Some(vmpal::Templates::default());
        }
        vmpal_run_as(self.primary_user.as_deref())
            .map_err(|err| err.message().to_owned())
            .and_then(|run_as| {
                vmpal::vm_templates(run_as, Path::new(&self.state_dir), host::shutdown_flag())
            })
            .inspect_err(|err| {
                tracing::warn!(%err, "could not list the VMPal templates for node state");
            })
            .ok()
    }
}

/// The Mac's WireGuard address, which its host Conn Server registration reaches Hub from.
pub(crate) fn wireguard_ip(wg: &WireGuardManager) -> Option<Ipv4Addr> {
    wg.interface()?;
    wg.list()
        .into_iter()
        .find(|network| network.active)?
        .ip?
        .parse()
        .ok()
}

/// The results journal folder in the agent's state folder.
pub(crate) fn journal_dir(state_dir: impl AsRef<Path>) -> PathBuf {
    state_dir.as_ref().join("journal")
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::{lan_peers, remote_control_terminal, scaleset};
    use super::*;

    pub(in crate::macos) fn ctx() -> MacContext {
        let state_dir = std::env::temp_dir().display().to_string();
        let sync = Arc::new(MacSync::new(&state_dir));
        let scaleset = Arc::new(scaleset::NativeRunner::new(
            Path::new(&state_dir),
            scaleset::NativeRunnerConfig::default(),
        ));
        let wireguard = WireGuardManager::new(&state_dir);
        let lan_peers_trigger = wireguard.tunnel_up_notify();
        MacContext {
            node: "mac".into(),
            wire: "mac".into(),
            hub_key: HubKey::default(),
            hub_origin: HubOrigin::default(),
            sync,
            state_dir,
            primary_user: None,
            started_at: Utc::now(),
            runtime_version: None,
            awaiting_fixed_path: false,
            remote_control: Default::default(),
            terminal: remote_control_terminal::tests::unused(),
            devices: crate::macos::devices::Supervisor::unused(),
            routes: Arc::new(vmpal::Routes::new(Box::new(|_| Err("no routes".into())))),
            links: Arc::new(vmpal::Links::unused()),
            scaleset,
            wireguard,
            lan_peers_trigger,
            lan_addresses: Box::new(lan_peers::current_lan_addresses),
            scans: HostScans::live(),
        }
    }

    #[test]
    fn host_remote_control_status_refreshes_cached_node_state() {
        use orbit_proto::state::NodeRemoteControlStatus::{NeedsPermissions, NotRunning, Ready};
        let ctx = ctx();
        let mut state = ctx.fast_baseline_node_state();
        ctx.remote_control.set_opted_in(true);
        for status in [NeedsPermissions, Ready, NotRunning] {
            ctx.remote_control
                .report(orbit_proto::host_link::StatusFrame::Legacy(status));
            ctx.refresh_network_state(&mut state);
            assert_eq!(state.remote_control, Some(status));
        }
    }

    /// The Hub gates its orders on both, and on the pin the Mac reports beside them.
    #[test]
    fn a_mac_announces_the_pin_and_the_lane() {
        let state = serde_json::to_value(ctx().fast_baseline_node_state()).unwrap();
        let known: orbit_proto::state::KnownRoles = serde_json::from_value(state).unwrap();
        assert!(known.supports(orbit_proto::HUB_KEY_PIN_CAPABILITY));
        assert!(known.supports(orbit_proto::BULK_LANE_CAPABILITY));
    }

    /// The Hub sends its origin to an agent that announces that it keeps it. That is this agent's own word in each of its
    /// reports: the list that every agent shares does not hold it.
    #[test]
    fn a_mac_announces_that_it_takes_the_hub_url() {
        let mut ctx = ctx();
        for awaiting_fixed_path in [false, true] {
            ctx.awaiting_fixed_path = awaiting_fixed_path;
            for state in [ctx.fast_baseline_node_state(), ctx.build_node_state()] {
                let state = serde_json::to_value(state).unwrap();
                let known: orbit_proto::state::KnownRoles = serde_json::from_value(state).unwrap();
                assert!(known.supports(orbit_proto::HUB_URL_CAPABILITY));
            }
        }
        assert!(!orbit_proto::CAPABILITIES.contains(&orbit_proto::HUB_URL_CAPABILITY));
    }

    /// No Mac has a `ufw`, and this agent refuses both the order and the call.
    #[test]
    fn a_mac_does_not_announce_that_it_retires_ufw() {
        let mut ctx = ctx();
        for awaiting_fixed_path in [false, true] {
            ctx.awaiting_fixed_path = awaiting_fixed_path;
            for state in [ctx.fast_baseline_node_state(), ctx.build_node_state()] {
                let state = serde_json::to_value(state).unwrap();
                let known: orbit_proto::state::KnownRoles = serde_json::from_value(state).unwrap();
                assert!(!known.capabilities.is_empty());
                assert!(!known.supports(orbit_proto::FIREWALL_UFW_RETIRE_CAPABILITY));
            }
        }
    }

    #[test]
    fn build_node_state_advertises_drift_scan_while_fast_baseline_and_awaiting_fixed_path_omit_it()
    {
        let mut c = ctx();
        c.runtime_version = Some("1111111111111111111111111111111111111111".into());

        // Fast baseline skips /Applications scan and MUST NOT advertise drift_scan.
        c.awaiting_fixed_path = false;
        let baseline = c.fast_baseline_node_state();
        assert!(
            !baseline
                .extra_capabilities
                .iter()
                .any(|cap| cap == orbit_proto::MACOS_APP_INSTALL_DRIFT_SCAN_CAPABILITY),
            "fast_baseline_node_state must not advertise drift_scan before a real /Applications scan"
        );

        // awaiting_fixed_path skips /Applications scan and MUST NOT advertise drift_scan.
        c.awaiting_fixed_path = true;
        let awaiting = c.build_node_state();
        assert!(
            !awaiting
                .extra_capabilities
                .iter()
                .any(|cap| cap == orbit_proto::MACOS_APP_INSTALL_DRIFT_SCAN_CAPABILITY),
            "awaiting_fixed_path must not advertise drift_scan"
        );

        // Full build_node_state advertises drift_scan and always includes `tools["orbit"]`.
        c.awaiting_fixed_path = false;
        let full = c.build_node_state();
        assert!(
            full.extra_capabilities
                .iter()
                .any(|cap| cap == orbit_proto::MACOS_APP_INSTALL_DRIFT_SCAN_CAPABILITY),
            "full build_node_state must advertise drift_scan"
        );
        assert_eq!(
            full.tools
                .get("orbit")
                .and_then(|m| m.get("orbit-agent"))
                .map(String::as_str),
            Some("1111111111111111111111111111111111111111")
        );
    }

    #[test]
    fn refresh_network_state_refreshes_orbit_apps_when_drift_scan_enabled() {
        let tmp = tempfile::tempdir().unwrap();
        let sys_apps = tmp.path().join("Applications");
        std::fs::create_dir_all(&sys_apps).unwrap();

        let mut c = ctx();
        c.state_dir = tmp.path().join("state").to_string_lossy().into_owned();
        std::fs::create_dir_all(&c.state_dir).unwrap();
        c.runtime_version = Some("1111111111111111111111111111111111111111".into());
        c.awaiting_fixed_path = false;

        // Cached report from before a newly installed `.app` arrived, advertising drift_scan.
        let mut report = c.fast_baseline_node_state();
        report
            .extra_capabilities
            .push(orbit_proto::MACOS_APP_INSTALL_DRIFT_SCAN_CAPABILITY.to_owned());
        assert!(
            !report
                .tools
                .get("orbit")
                .is_some_and(|m| m.contains_key("conn"))
        );

        // Simulate `macos.app_install` installing Conn.app right before a network event.
        let contents = sys_apps.join("Conn.app").join("Contents");
        std::fs::create_dir_all(&contents).unwrap();
        let commit = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let mut dict = plist::Dictionary::new();
        dict.insert(
            "CFBundleIdentifier".into(),
            plist::Value::String("dev.hardimpact.conn".into()),
        );
        dict.insert(
            "OrbitSourceCommit".into(),
            plist::Value::String(commit.into()),
        );
        let mut buf = Vec::new();
        plist::Value::Dictionary(dict)
            .to_writer_xml(&mut buf)
            .unwrap();
        std::fs::write(contents.join("Info.plist"), buf).unwrap();

        c.refresh_network_state_with_apps(&mut report, &sys_apps, None);
        let orbit_map = report.tools.get("orbit").expect("orbit tools map");
        assert_eq!(
            orbit_map.get("orbit-agent").map(String::as_str),
            Some("1111111111111111111111111111111111111111")
        );
        assert_eq!(orbit_map.get("conn").map(String::as_str), Some(commit));

        // Baseline report WITHOUT drift_scan capability must not scan /Applications on refresh.
        let mut baseline = c.fast_baseline_node_state();
        c.refresh_network_state_with_apps(&mut baseline, &sys_apps, None);
        assert!(
            !baseline
                .tools
                .get("orbit")
                .is_some_and(|m| m.contains_key("conn")),
            "baseline without drift_scan should not scan /Applications"
        );
    }
}
