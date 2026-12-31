//! What the Hub says about each physical Mac: its switches, what they serve now and what it still needs.
//!
//! The Hub is the only source. A switch shows the setting the Hub holds; the status beside it shows what the Mac last
//! reported it applied.

use conn_client::device_hub::{DevicePlatform, RelayDevice};
use conn_orbit::fleet::{DevicePlatformStatus, OrbitFleetClient, OrbitFleetNode, OrbitNodeTool};

use super::ScreenCandidate;

/// The part of the Orbit fleet Devices shows.
#[derive(Clone, Debug, Default)]
pub struct DeviceFleet {
    /// Every node of the Hub's registry. `None` until it was read.
    pub nodes: Option<Vec<OrbitFleetNode>>,
    /// Names the read `nodes` come from. The app hands the same read over many times, and the panel may know more by
    /// then: it applies each read once.
    pub read: u64,
    /// Running Mac VMs that accept viewers.
    pub vms: Vec<ScreenCandidate>,
    /// The node this Conn runs on: it cannot watch its own screen.
    pub local_node: Option<String>,
    /// The node the open thread runs on.
    pub current_node: Option<String>,
    /// Answers for the nodes, and signs every connection to one.
    pub hub: Option<OrbitFleetClient>,
    /// The Hub refused this device. Until its access is refreshed the panel asks nothing by itself and keeps what it
    /// shows.
    pub refused: bool,
}

/// How a status is meant. Only a problem has a color; everything else is grey.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Tone {
    Success,
    Warning,
    Error,
    Muted,
    Progress,
}

impl Tone {
    pub(super) const fn is_problem(self) -> bool {
        matches!(self, Self::Warning | Self::Error)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Status {
    pub(super) tone: Tone,
    pub(super) label: &'static str,
}

const fn status(tone: Tone, label: &'static str) -> Status {
    Status { tone, label }
}

/// What a person installs on a Mac before one platform works there. The other platform does not wait for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Need {
    Xcode,
    AndroidSdk,
}

impl Need {
    pub(super) const ALL: [Self; 2] = [Self::Xcode, Self::AndroidSdk];

    const fn reported(self) -> DevicePlatformStatus {
        match self {
            Self::Xcode => DevicePlatformStatus::XcodeMissing,
            Self::AndroidSdk => DevicePlatformStatus::AndroidSdkMissing,
        }
    }

    pub(super) const fn platform(self) -> DevicePlatform {
        match self {
            Self::Xcode => DevicePlatform::Ios,
            Self::AndroidSdk => DevicePlatform::Android,
        }
    }

    pub(super) const fn title(self) -> &'static str {
        match self {
            Self::Xcode => "Install Xcode to use iOS simulators",
            Self::AndroidSdk => "Install the Android SDK to use Android emulators",
        }
    }

    pub(super) const fn missing(self) -> &'static str {
        match self {
            Self::Xcode => "Xcode missing",
            Self::AndroidSdk => "Android SDK missing",
        }
    }
}

pub(super) const fn platform_name(platform: DevicePlatform) -> &'static str {
    match platform {
        DevicePlatform::Ios => "iOS",
        DevicePlatform::Android => "Android",
    }
}

fn reported(mac: &OrbitFleetNode, platform: DevicePlatform) -> Option<DevicePlatformStatus> {
    match platform {
        DevicePlatform::Ios => mac.devices.ios,
        DevicePlatform::Android => mac.devices.android,
    }
}

/// Whether the switches mean anything on `node`: a Mac that runs an Orbit Agent.
pub(super) fn is_eligible(node: &OrbitFleetNode) -> bool {
    node.managed
        && node
            .platform
            .as_deref()
            .is_some_and(|platform| platform.eq_ignore_ascii_case("macos"))
}

pub(super) fn is_enabled(mac: &OrbitFleetNode) -> bool {
    mac.remote_control_enabled || mac.devices_enabled
}

/// Whether the Mac's relay lists and streams `platform` now.
pub(super) fn serves(mac: &OrbitFleetNode, platform: DevicePlatform) -> bool {
    mac.online
        && mac.devices_enabled
        && reported(mac, platform) == Some(DevicePlatformStatus::Ready)
}

pub(super) fn serves_any(mac: &OrbitFleetNode) -> bool {
    serves(mac, DevicePlatform::Ios) || serves(mac, DevicePlatform::Android)
}

/// What is missing for a platform of an online Mac with Simulators on.
pub(super) fn needs(mac: &OrbitFleetNode) -> Vec<Need> {
    let missing = |need: &Need| reported(mac, need.platform()) == Some(need.reported());
    if mac.online && mac.devices_enabled {
        Need::ALL.into_iter().filter(missing).collect()
    } else {
        Vec::new()
    }
}

/// Whether the Mac's Screen waits for a permission that only a person there can give.
pub(super) fn needs_permission(mac: &OrbitFleetNode) -> bool {
    mac.online
        && mac.remote_control_enabled
        && mac.remote_control.as_deref() == Some("needs_permissions")
}

pub(super) fn screen_ready(mac: &OrbitFleetNode) -> bool {
    mac.online && mac.remote_control_enabled && mac.remote_control.as_deref() == Some("ready")
}

/// The Screen switch: Remote Control of the Mac's own desktop.
pub(super) fn screen_status(mac: &OrbitFleetNode) -> Status {
    if !mac.remote_control_enabled {
        return status(Tone::Muted, "Off");
    }
    if !mac.online {
        return status(Tone::Warning, "Offline");
    }
    match mac.remote_control.as_deref() {
        Some("ready") => status(Tone::Success, "Ready"),
        Some("needs_permissions") => status(Tone::Warning, "Needs permission"),
        _ => status(Tone::Progress, "Starting"),
    }
}

/// How far the Mac is with the tools behind Simulators.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Setup {
    pub(super) title: String,
    pub(super) detail: String,
    /// The tools are installed and start now.
    pub(super) starting: bool,
    pub(super) failed: bool,
}

/// The Tools a Mac's devices run on, with the name shown for each.
const DEVICE_TOOLS: [(&str, &str, &str); 3] = [
    ("npm", "expo-device-hub", "expo-device-hub"),
    ("npm", "agent-device", "agent-device"),
    ("brew", "node", "Node"),
];

fn tool<'a>(
    tools: &'a [OrbitNodeTool],
    (manager, package, _): (&str, &str, &str),
) -> Option<&'a OrbitNodeTool> {
    tools
        .iter()
        .find(|tool| tool.manager == manager && tool.package == package)
}

/// What an online Mac still does before Simulators serve anything, or `None` once it reported what each platform needs.
/// `tools` are the Hub's Tool records, once read.
pub(super) fn setup(mac: &OrbitFleetNode, tools: Option<&[OrbitNodeTool]>) -> Option<Setup> {
    let devices = [mac.devices.ios, mac.devices.android];
    let waits = devices.contains(&Some(DevicePlatformStatus::Starting)) || devices == [None, None];
    if !(mac.online && mac.devices_enabled && waits) {
        return None;
    }
    let names = || DEVICE_TOOLS.map(|(_, _, name)| name).join(", ");
    let Some(tools) = tools else {
        return Some(Setup {
            title: "Setting up device tools…".to_owned(),
            detail: names(),
            starting: false,
            failed: false,
        });
    };
    for wanted in DEVICE_TOOLS {
        if let Some(failed) = tool(tools, wanted).filter(|tool| tool.status == "failed") {
            let code = failed.error_code.as_deref().unwrap_or("tool.failed");
            return Some(Setup {
                title: format!("Could not install {}", wanted.2),
                detail: format!("{code} · Orbit tries again"),
                starting: false,
                failed: true,
            });
        }
    }
    let installed = DEVICE_TOOLS
        .iter()
        .all(|wanted| tool(tools, *wanted).is_some_and(|tool| tool.status == "installed"));
    Some(Setup {
        title: if installed {
            "Starting device tools…"
        } else {
            "Installing device tools…"
        }
        .to_owned(),
        detail: if installed {
            format!("Connecting to device hub on {}", mac.name)
        } else {
            names()
        },
        starting: installed,
        failed: false,
    })
}

/// The Simulators switch: iOS needs Xcode, Android its SDK, and each works without the other.
pub(super) fn simulators_status(mac: &OrbitFleetNode, tools: Option<&[OrbitNodeTool]>) -> Status {
    if !mac.devices_enabled {
        return status(Tone::Muted, "Off");
    }
    if !mac.online {
        return status(Tone::Warning, "Offline");
    }
    if let Some(setup) = setup(mac, tools) {
        return if setup.failed {
            status(Tone::Error, "Setup failed")
        } else {
            status(Tone::Progress, "Setting up")
        };
    }
    match needs(mac).first() {
        Some(Need::Xcode) => status(Tone::Warning, "Needs Xcode"),
        Some(Need::AndroidSdk) => status(Tone::Warning, "Android SDK missing"),
        None if serves_any(mac) => status(Tone::Success, "Ready"),
        None => status(Tone::Muted, "Not ready"),
    }
}

/// One status for a Mac: the worst of the switches that are on.
pub(super) fn mac_status(mac: &OrbitFleetNode, tools: Option<&[OrbitNodeTool]>) -> Status {
    let rank = |status: &Status| match status.tone {
        Tone::Error => 4,
        Tone::Warning => 3,
        Tone::Progress => 2,
        Tone::Muted => 1,
        Tone::Success => 0,
    };
    [
        mac.remote_control_enabled.then(|| screen_status(mac)),
        mac.devices_enabled.then(|| simulators_status(mac, tools)),
    ]
    .into_iter()
    .flatten()
    .max_by_key(rank)
    .unwrap_or(status(Tone::Muted, "Off"))
}

/// Whether "Turn on a Mac" shows: there are Macs, and every switch of every one is off.
pub(super) fn is_first_run(macs: &[OrbitFleetNode]) -> bool {
    !macs.is_empty() && !macs.iter().any(is_enabled)
}

/// The device of `devices` that is the running `name`, last seen as `id`, or `None` when none or several can be.
///
/// A simulator is its UDID: two runtimes can have the same model name. An emulator is its virtual device's name: its ID
/// is a port, which the next emulator can get. One that goes by its serial has no name the Mac could read.
pub(super) fn running_as<'a>(
    devices: &'a [RelayDevice],
    platform: DevicePlatform,
    id: &str,
    name: &str,
) -> Option<&'a RelayDevice> {
    let mut same = devices.iter().filter(|device| {
        device.running
            && device.platform == platform
            && match platform {
                DevicePlatform::Ios => device.id == id,
                DevicePlatform::Android => device.name == name && device.name != device.id,
            }
    });
    same.next().filter(|_| same.next().is_none())
}

/// The versions the Mac runs, for the tools that have one of their own.
pub(super) fn tool_versions(tools: &[OrbitNodeTool]) -> Vec<String> {
    DEVICE_TOOLS[..2]
        .iter()
        .filter_map(|wanted| {
            let version = tool(tools, *wanted)?.installed_version.as_deref()?;
            Some(format!("{} {version}", wanted.2))
        })
        .collect()
}

/// `14m ago`, from when the Hub last heard from the Mac.
pub(super) fn last_seen(mac: &OrbitFleetNode, now_ms: i64) -> String {
    let seen = mac
        .last_seen
        .as_deref()
        .and_then(conn_state::parse_iso8601_epoch_ms);
    let Some(seen) = seen else {
        return "recently".to_owned();
    };
    match now_ms.saturating_sub(seen) / 60_000 {
        ..=0 => "just now".to_owned(),
        minutes @ 1..=59 => format!("{minutes}m ago"),
        minutes @ 60..=1439 => format!("{}h ago", minutes / 60),
        minutes => format!("{}d ago", minutes / 1440),
    }
}

/// What returns with an offline Mac.
pub(super) fn resumes(mac: &OrbitFleetNode) -> String {
    let what = match (mac.remote_control_enabled, mac.devices_enabled) {
        (true, true) => "Screen and simulators resume",
        (false, true) => "Simulators resume",
        _ => "Screen resumes",
    };
    format!("{what} when {} reconnects.", mac.name)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// A Mac with Screen and Simulators as given, its Screen report and its platform report.
    fn mac(
        screen: bool,
        simulators: bool,
        remote_control: &str,
        devices: serde_json::Value,
    ) -> OrbitFleetNode {
        serde_json::from_value(json!({
            "name": "node-3", "host": "h", "platform": "macos", "online": true,
            "settings": {"remote_control": screen, "devices": simulators},
            "remote_control": remote_control, "devices": devices,
        }))
        .expect("node")
    }

    fn tools(status: &str) -> Vec<OrbitNodeTool> {
        serde_json::from_value(json!([
            {"manager": "brew", "package": "node", "status": "installed", "installed_version": "26.1.0"},
            {"manager": "npm", "package": "expo-device-hub", "status": "installed", "installed_version": "0.22.1"},
            {"manager": "npm", "package": "agent-device", "status": status,
             "installed_version": (status == "installed").then_some("0.21.36"),
             "error_code": (status == "failed").then_some("tool.manager_failed")},
        ]))
        .expect("tools")
    }

    #[test]
    fn devices_each_switch_has_its_own_status() {
        let ready = json!({"ios": "ready", "android": "ready"});
        for (screen, simulators, expected) in [
            (true, false, ("Ready", "Off", "Ready")),
            (false, true, ("Off", "Ready", "Ready")),
            (true, true, ("Ready", "Ready", "Ready")),
            (false, false, ("Off", "Off", "Off")),
        ] {
            let mac = mac(screen, simulators, "ready", ready.clone());
            assert_eq!(
                (
                    screen_status(&mac).label,
                    simulators_status(&mac, None).label,
                    mac_status(&mac, None).label
                ),
                expected
            );
        }
    }

    #[test]
    fn devices_a_missing_sdk_keeps_the_other_platform() {
        use DevicePlatform::{Android, Ios};
        for (devices, need, label, serving, waiting) in [
            (
                json!({"ios": "xcode_missing", "android": "ready"}),
                Need::Xcode,
                "Needs Xcode",
                Android,
                Ios,
            ),
            (
                json!({"ios": "ready", "android": "android_sdk_missing"}),
                Need::AndroidSdk,
                "Android SDK missing",
                Ios,
                Android,
            ),
        ] {
            let mac = mac(true, true, "ready", devices);
            assert_eq!(needs(&mac), [need]);
            assert_eq!(mac_status(&mac, None), status(Tone::Warning, label));
            assert!(serves(&mac, serving) && !serves(&mac, waiting));
            assert!(screen_ready(&mac));
        }
    }

    #[test]
    fn devices_setup_follows_the_hubs_tool_records() {
        let mac = mac(
            false,
            true,
            "ready",
            json!({"ios": "starting", "android": "starting"}),
        );
        let title = |tools: Option<&[OrbitNodeTool]>| setup(&mac, tools).expect("setup").title;
        assert_eq!(title(None), "Setting up device tools…");
        assert_eq!(title(Some(&[])), "Installing device tools…");
        assert_eq!(
            title(Some(&tools("installing"))),
            "Installing device tools…"
        );
        assert_eq!(title(Some(&tools("installed"))), "Starting device tools…");
        let failed = tools("failed");
        assert_eq!(
            setup(&mac, Some(&failed)),
            Some(Setup {
                title: "Could not install agent-device".into(),
                detail: "tool.manager_failed · Orbit tries again".into(),
                starting: false,
                failed: true,
            })
        );
        assert_eq!(mac_status(&mac, Some(&failed)).tone, Tone::Error);
        assert_eq!(
            tool_versions(&tools("installed")),
            ["expo-device-hub 0.22.1", "agent-device 0.21.36"]
        );
    }

    #[test]
    fn devices_first_run_needs_every_switch_off() {
        let off = || mac(false, false, "ready", json!({}));
        assert!(!is_first_run(&[]), "without a Mac there is none to turn on");
        assert!(is_first_run(&[off(), off()]));
        let starting = json!({"ios": "starting", "android": "starting"});
        for (screen, simulators) in [(true, false), (false, true)] {
            let on = mac(screen, simulators, "not_running", starting.clone());
            assert!(!is_first_run(&[off(), on]), "also while it only starts");
        }
    }

    #[test]
    fn devices_are_the_same_by_udid_or_by_virtual_device() {
        use DevicePlatform::{Android, Ios};
        let list = |devices: serde_json::Value| -> Vec<RelayDevice> {
            serde_json::from_value(devices).expect("devices")
        };
        let device = |id: &str, name: &str, platform: &str| json!({"id": id, "name": name, "platform": platform, "running": true});
        // Pixel B took Pixel A's port, and A runs on another one.
        let swapped = list(json!([
            device("emulator-5554", "Pixel_B", "android"),
            device("emulator-5556", "Pixel_A", "android"),
        ]));
        let found = running_as(&swapped, Android, "emulator-5554", "Pixel_A");
        assert_eq!(found.expect("Pixel_A").id, "emulator-5556");
        assert_eq!(
            running_as(&swapped[..1], Android, "emulator-5554", "Pixel_A"),
            None
        );
        // Two of one name, or one the Mac could not name, are nobody.
        let twice = list(json!([
            device("emulator-5554", "Pixel_A", "android"),
            device("emulator-5556", "Pixel_A", "android"),
        ]));
        assert_eq!(
            running_as(&twice, Android, "emulator-5554", "Pixel_A"),
            None
        );
        let unnamed = list(json!([device("emulator-5554", "emulator-5554", "android")]));
        assert_eq!(
            running_as(&unnamed, Android, "emulator-5554", "emulator-5554"),
            None
        );
        // The same model on two runtimes.
        let phones = list(json!([
            device("UDID-27", "iPhone 16", "ios"),
            device("UDID-26", "iPhone 16", "ios"),
        ]));
        assert_eq!(
            running_as(&phones, Ios, "UDID-26", "iPhone 16")
                .expect("phone")
                .id,
            "UDID-26"
        );
        assert_eq!(running_as(&phones[..1], Ios, "UDID-26", "iPhone 16"), None);
    }

    #[test]
    fn devices_only_managed_macs_have_switches() {
        let node = |platform: &str, agent: &str| -> OrbitFleetNode {
            serde_json::from_value(json!({"name": "n", "host": "h", "platform": platform,
                "agent": {"state": agent}}))
            .expect("node")
        };
        assert!(is_eligible(&node("macos", "online")) && is_eligible(&node("macos", "offline")));
        assert!(
            !is_eligible(&node("macos", "agentless")) && !is_eligible(&node("linux", "online"))
        );
    }

    #[test]
    fn devices_offline_says_since_when_and_what_returns() {
        let mut mac = mac(true, true, "ready", json!({}));
        mac.online = false;
        assert_eq!(last_seen(&mac, 0), "recently");
        assert_eq!(mac_status(&mac, None), status(Tone::Warning, "Offline"));
        mac.last_seen = Some("2026-12-26T09:00:00Z".into());
        let at = conn_state::parse_iso8601_epoch_ms("2026-12-26T09:14:30Z").expect("time");
        assert_eq!(last_seen(&mac, at), "14m ago");
        assert_eq!(last_seen(&mac, at + 3 * 3_600_000), "3h ago");
        assert_eq!(
            resumes(&mac),
            "Screen and simulators resume when node-3 reconnects."
        );
        mac.devices_enabled = false;
        assert_eq!(resumes(&mac), "Screen resumes when node-3 reconnects.");
    }
}
