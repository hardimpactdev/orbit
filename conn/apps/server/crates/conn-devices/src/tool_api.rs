//! The four device tools agents call over `/mcp`, on the Macs of [`crate::macs`]. The caller is a
//! thread with device access; `conn-mcp` checks that and renders the answers.
//!
//! Each listing asks the Hub again, through the host. The machine's own simulators and the SSH
//! hosts of the Device panel are never listed, used or fallen back to here.

use serde_json::{Map, Value, json};

use crate::{
    errors::DeviceError,
    hub,
    macs::{CommandOwner, Mac, MacSession, Macs},
    model::{Device, Session},
    service::Devices,
};

/// The text a thread without device access gets.
pub const ACCESS_OFF: &str = "This thread has no device access. Only a main thread in a Linux Orbit Instance can use devices, on the Macs whose \"Allow agents to use devices\" setting is on in Orbit.";

const NO_MACS: &str = "No Mac lets this Instance's agents use its devices. Ask the user to turn on Simulators and \"Allow agents to use devices\" for a Mac in Orbit, and to give this Instance's host access to it.";

/// What the Hub allows now: the Macs, and the devices of those that were asked.
struct Listing {
    macs: Vec<Mac>,
    devices: Vec<Device>,
}

fn macs(devices: &Devices) -> Result<&std::sync::Arc<Macs>, DeviceError> {
    devices.macs().ok_or_else(|| DeviceError::tool(ACCESS_OFF))
}

fn str_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn named(name: &str, id: &str) -> String {
    format!("'{name}' (hostId {id})")
}

/// Whether `selector` is the host's ID or its name.
fn selects(selector: &str, id: &str, name: &str) -> bool {
    id == selector || name.eq_ignore_ascii_case(selector)
}

/// The permitted Macs, or the one `selector` names, with their devices.
async fn listing(
    macs: &std::sync::Arc<Macs>,
    selector: Option<&str>,
) -> Result<Listing, DeviceError> {
    let mut found = macs.list().await?;
    if let Some(selector) = selector.filter(|s| !s.is_empty()) {
        let known: Vec<String> = found
            .iter()
            .take(10)
            .map(|mac| format!("{} ({})", mac.name, mac.id))
            .collect();
        found.retain(|mac| selects(selector, &mac.id, &mac.name));
        if found.is_empty() {
            let selector: String = selector.chars().take(128).collect();
            return Err(DeviceError::tool(if known.is_empty() {
                format!("No device host {selector}. {NO_MACS}")
            } else {
                format!(
                    "No device host {selector}. The Macs that let this Instance's agents use devices: {}.",
                    known.join(", ")
                )
            }));
        }
    }
    let devices = macs.devices(&mut found).await;
    Ok(Listing {
        macs: found,
        devices,
    })
}

/// The one host of `hosts`, or the error that asks for `hostId`.
fn one_host<'a>(
    what: &str,
    hosts: impl Iterator<Item = (&'a str, String)>,
) -> Result<(), DeviceError> {
    let mut seen: Vec<(&str, String)> = Vec::new();
    for host in hosts {
        if !seen.contains(&host) {
            seen.push(host);
        }
    }
    if seen.len() < 2 {
        return Ok(());
    }
    let list: Vec<String> = seen.into_iter().map(|(_, name)| name).collect();
    Err(DeviceError::tool(format!(
        "{what} on more than one Mac: {}. Pass hostId.",
        list.join(", ")
    )))
}

impl Listing {
    fn mac(&self, id: &str) -> Option<&Mac> {
        self.macs.iter().find(|mac| mac.id == id)
    }

    fn host_name(&self, id: &str) -> String {
        self.mac(id)
            .map_or_else(|| id.to_owned(), |mac| named(&mac.name, id))
    }

    /// Why listed Macs gave no devices.
    fn problems(&self) -> String {
        self.macs
            .iter()
            .filter_map(|mac| mac.status.detail.clone())
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn pick(&self, device_id: Option<&str>, platform: Option<&str>) -> Result<Device, DeviceError> {
        let candidates: Vec<&Device> = self
            .devices
            .iter()
            .filter(|d| match device_id {
                Some(id) => d.id == id,
                None => platform.is_none_or(|p| d.platform == p),
            })
            .collect();
        let hosts = candidates
            .iter()
            .map(|d| (d.host_id.as_str(), self.host_name(&d.host_id)));
        one_host(
            &device_id.map_or_else(
                || "Devices are available".to_owned(),
                |id| format!("Device {id} is"),
            ),
            hosts,
        )?;
        if device_id.is_none()
            && platform.is_none()
            && candidates.iter().any(|d| d.platform == "ios")
            && candidates.iter().any(|d| d.platform == "android")
        {
            return Err(DeviceError::tool(
                "Both iOS and Android devices are available; pass platform or deviceId.",
            ));
        }
        if let Some(device) = candidates.iter().find(|d| d.booted).or(candidates.first()) {
            return Ok((*device).clone());
        }
        if self.macs.is_empty() {
            return Err(DeviceError::tool(NO_MACS));
        }
        let missing = match (device_id, platform) {
            (Some(id), _) => format!("No device {id} was found."),
            (None, Some(platform)) => format!("No {platform} devices were found."),
            (None, None) => "No simulators or emulators were found.".into(),
        };
        let problems = self.problems();
        Err(DeviceError::tool(if problems.is_empty() {
            format!("{missing} Call device_list for current ids.")
        } else {
            format!("{missing} {problems}")
        }))
    }
}

/// `device_list`.
pub async fn device_list(
    devices: &Devices,
    thread_id: &str,
    args: &Value,
) -> Result<Value, DeviceError> {
    let macs = macs(devices)?;
    let listing = listing(macs, str_arg(args, "hostId")).await?;
    let statuses: Map<String, Value> = listing
        .macs
        .iter()
        .map(|mac| (mac.id.clone(), mac.status.to_json()))
        .collect();
    let hosts: Vec<Value> = listing
        .macs
        .iter()
        .map(|mac| json!({ "id": mac.id, "label": mac.name, "kind": "node", "platforms": mac.platforms }))
        .collect();
    let open: Vec<Value> = macs
        .of_thread(thread_id)
        .iter()
        .map(|open| json!({ "hostId": open.session.host_id, "deviceId": open.session.device_id }))
        .collect();
    let mut out = json!({
        "hostStatuses": statuses,
        "hosts": hosts,
        "devices": listing.devices,
        "open": open,
    });
    if listing.macs.is_empty() {
        out["detail"] = json!(NO_MACS);
    }
    Ok(out)
}

/// `device_open` for the provider session `owner`. `server` is this server's own origin, which
/// the returned command calls.
pub async fn device_open(
    devices: &Devices,
    owner: CommandOwner,
    server: &str,
    args: &Value,
) -> Result<Value, DeviceError> {
    let macs = macs(devices)?;
    let ticket = macs.ticket(owner);
    let listing = listing(macs, str_arg(args, "hostId")).await?;
    let device = listing.pick(str_arg(args, "deviceId"), str_arg(args, "platform"))?;
    let Some(mac) = listing.mac(&device.host_id) else {
        return Err(DeviceError::tool(NO_MACS));
    };
    let open = macs.open(ticket, &mac.name, device).await?;
    let command = format!(
        "{} {} {server} {}",
        shell_word(&macs.program().display().to_string()),
        crate::command::SUBCOMMAND,
        open.command_id()
    );
    Ok(json!({
        "device": open.device,
        "screen": { "width": open.width, "height": open.height },
        "agentDevice": { "command": command },
        "quickStart": quick_start(&open, &command),
    }))
}

/// The thread's open sessions that `hostId` and `deviceId` name.
fn open_sessions(macs: &Macs, thread_id: &str, args: &Value) -> Vec<MacSession> {
    let (host, device) = (str_arg(args, "hostId"), str_arg(args, "deviceId"));
    macs.of_thread(thread_id)
        .into_iter()
        .filter(|open| {
            host.is_none_or(|h| selects(h, &open.session.host_id, &open.mac))
                && device.is_none_or(|d| open.session.device_id == d)
        })
        .collect()
}

fn one_session_host(device_id: &str, open: &[MacSession]) -> Result<(), DeviceError> {
    let hosts = open.iter().map(|open| {
        let Session { host_id, .. } = &open.session;
        (host_id.as_str(), named(&open.mac, host_id))
    });
    one_host(&format!("Device {device_id} is open"), hosts)
}

/// `device_screenshot`: the metadata and the PNG, base64.
pub async fn device_screenshot(
    devices: &Devices,
    thread_id: &str,
    args: &Value,
) -> Result<(Value, String), DeviceError> {
    let macs = macs(devices)?;
    let open = open_sessions(macs, thread_id, args);
    if let Some(device_id) = str_arg(args, "deviceId") {
        one_session_host(device_id, &open)?;
    }
    let Some(target) = open.last() else {
        return Err(DeviceError::tool(match str_arg(args, "deviceId") {
            None => "No device is open in this thread. Call device_open first.".to_owned(),
            Some(id) => format!("Device {id} is not open in this thread. Call device_open first."),
        }));
    };
    let png = macs.screenshot(target).await?;
    let (width, height) = hub::png_dimensions(&png);
    Ok((
        json!({
            "device": target.device,
            "screenshot": { "mimeType": "image/png", "width": width, "height": height },
        }),
        conn_support::base64::encode(&png),
    ))
}

/// The text `device_screenshot` fails with.
pub fn screenshot_failure_text(error: &DeviceError) -> String {
    match error {
        DeviceError::Operation {
            reason: "hub_rejected",
            ..
        } => format!(
            "{} Call device_list to check the device state, and device_open if it needs to be reopened.",
            error.message()
        ),
        other => other.message(),
    }
}

/// `device_close`. Without arguments it closes every device of the thread; one that is not open
/// is closed already.
pub async fn device_close(
    devices: &Devices,
    thread_id: &str,
    args: &Value,
) -> Result<Value, DeviceError> {
    let macs = macs(devices)?;
    let device_id = str_arg(args, "deviceId");
    let host_id = match str_arg(args, "hostId") {
        Some(selector) => {
            let open = open_sessions(macs, thread_id, &json!({ "hostId": selector }));
            let named = open.first().map(|open| open.session.host_id.clone());
            Some(named.unwrap_or_else(|| selector.to_owned()))
        }
        None => None,
    };
    if let Some(device_id) = device_id {
        one_session_host(device_id, &open_sessions(macs, thread_id, args))?;
    }
    macs.close(thread_id, host_id.as_deref(), device_id).await?;
    Ok(json!({}))
}

fn shell_word(value: &str) -> String {
    let safe = !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_./:-".contains(c));
    if safe {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', "'\"'\"'"))
    }
}

fn quick_start(open: &MacSession, command: &str) -> String {
    let buttons = if open.device.platform == "ios" {
        "home  # or lock"
    } else {
        "home  # or back, lock"
    };
    [
        format!(
            "{} is open on {}. Its screen is {} x {} pixels, from the top left corner.",
            open.device.name, open.mac, open.width, open.height
        ),
        "Control it with this command. It is bound to this thread, agent session and device, and takes no options:".into(),
        format!("  {command} launch <bundle-or-package-id>  # an installed app"),
        format!("  {command} tap <x> <y>"),
        format!("  {command} swipe <from-x> <from-y> <to-x> <to-y> [duration-ms]"),
        format!("  {command} text \"<text>\"  # into the focused field"),
        format!("  {command} button {buttons}"),
        "Call device_screenshot to look, before and after input. Its pixels are the command's coordinates.".into(),
        "It has no other actions: it installs nothing and opens no links. Do not reach the Mac another way for them; tell the user what is missing.".into(),
        "The command ends when the device closes or opens again, when the user turns access off, and when Conn or this agent session restarts. Then call device_open again.".into(),
    ]
    .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::HostStatus;

    fn mac(name: &str, status: HostStatus) -> Mac {
        Mac {
            name: name.into(),
            id: format!("node:{name}"),
            platforms: Vec::new(),
            status,
        }
    }

    fn device(host: &str, id: &str, platform: &str, booted: bool) -> Device {
        Device {
            host_id: host.into(),
            id: id.into(),
            platform: platform.into(),
            name: "A".into(),
            version: String::new(),
            booted,
            physical: false,
        }
    }

    #[test]
    fn device_session_picks_one_device_or_says_what_to_pass() {
        let ready = || HostStatus::new("ready", None);
        let two = Listing {
            macs: vec![mac("mini", ready()), mac("studio", ready())],
            devices: vec![
                device("node:mini", "a", "ios", false),
                device("node:studio", "a", "ios", true),
            ],
        };
        let error = |picked: Result<Device, DeviceError>| picked.err().map(|e| e.message());
        assert_eq!(
            error(two.pick(Some("a"), None)).as_deref(),
            Some(
                "Device a is on more than one Mac: 'mini' (hostId node:mini), 'studio' (hostId node:studio). Pass hostId."
            ),
            "ambiguous"
        );
        let one = Listing {
            macs: vec![mac("mini", ready())],
            devices: vec![
                device("node:mini", "a", "ios", false),
                device("node:mini", "b", "ios", true),
                device("node:mini", "c", "android", true),
            ],
        };
        assert_eq!(
            one.pick(None, Some("ios")).ok().map(|d| d.id).as_deref(),
            Some("b"),
            "a running device first"
        );
        assert_eq!(
            error(one.pick(None, None)).as_deref(),
            Some("Both iOS and Android devices are available; pass platform or deviceId."),
            "both platforms"
        );
        let offline = Listing {
            macs: vec![mac(
                "mini",
                HostStatus::new("offline", Some("mini is offline.".into())),
            )],
            devices: Vec::new(),
        };
        assert_eq!(
            error(offline.pick(Some("a"), None)).as_deref(),
            Some("No device a was found. mini is offline."),
            "offline"
        );
    }
}
