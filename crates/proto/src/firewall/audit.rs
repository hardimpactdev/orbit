//! The reply of `firewall.audit`: who reached what over WireGuard, and what listens on the node.
//!
//! Each section has its own status, so one failed read never hides the others and never looks like an empty list.

use std::net::{IpAddr, Ipv4Addr};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::PolicyMode;

/// The most bytes of the whole reply, however it is served: the agent's answer, the Hub's HTTP body, and the MCP reply
/// that carries this body as a JSON string.
pub const MAX_REPLY_BYTES: usize = 512 * 1024;

/// The most bytes of all entries together. What is left holds the statuses and the envelopes around them.
const MAX_ENTRY_BYTES: usize = MAX_REPLY_BYTES - 16 * 1024;
/// The most entries and bytes of each section. The flows, at most both full sets, get every byte the others leave.
const MAX_RULES: (usize, usize) = (1200, 80 * 1024);
const MAX_LISTENERS: (usize, usize) = (512, 48 * 1024);
const MAX_DOCKER_PORTS: (usize, usize) = (512, 40 * 1024);
const MAX_UFW_RULES: (usize, usize) = (512, 40 * 1024);
const MAX_GRANTS: (usize, usize) = (128, 16 * 1024);
const MAX_FLOWS: usize = 2048;

/// Whether a section was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Read: `items` holds what is there, which can be nothing.
    Ok,
    /// Nothing to read: Docker or `ufw` is not installed, or a `coexist` node needs no Orbit table.
    Absent,
    /// `ufw` is installed and switched off.
    Inactive,
    /// Not read; `error_code` says why.
    Error,
}

/// One part of the audit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Section<T> {
    pub status: Status,
    /// Why the section was not read, with status `error` only.
    pub error_code: Option<String>,
    /// What was read; none unless the status is `ok`.
    pub items: Option<Vec<T>>,
    /// Whether entries were left out to keep the reply small.
    pub truncated: bool,
}

impl<T> Section<T> {
    /// A section that was read.
    pub fn ok(items: Vec<T>, truncated: bool) -> Self {
        Self {
            status: Status::Ok,
            error_code: None,
            items: Some(items),
            truncated,
        }
    }

    /// A section without entries: `absent` or `inactive`.
    pub fn without(status: Status) -> Self {
        Self {
            status,
            error_code: None,
            items: None,
            truncated: false,
        }
    }

    /// A section that could not be read.
    pub fn error(code: impl Into<String>) -> Self {
        Self {
            error_code: Some(code.into()),
            ..Self::without(Status::Error)
        }
    }
}

impl<T: Serialize> Section<T> {
    /// Keeps the first entries up to a count and a size, and answers the size of those it kept.
    fn fit(&mut self, (count, bytes): (usize, usize)) -> usize {
        let Some(items) = &mut self.items else {
            return 0;
        };
        let (mut kept, mut used) = (0, 0);
        for item in items.iter().take(count) {
            let size = served_size(item);
            if used + size > bytes {
                break;
            }
            used += size;
            kept += 1;
        }
        self.truncated |= kept < items.len();
        items.truncate(kept);
        used
    }
}

/// The bytes an entry and its comma take in the largest form the audit is served in: MCP puts the JSON in a JSON string,
/// which escapes every quote and backslash once more. An entry without a size fits nowhere.
fn served_size(item: &impl Serialize) -> usize {
    serde_json::to_string(item)
        .and_then(|json| serde_json::to_string(&json))
        // The quotes around the string belong to the envelope, and the comma to the entry.
        .map_or(usize::MAX / 2, |string| string.len() - 1)
}

/// What one node says about its access.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Audit {
    /// The node's firewall mode; none when its configuration could not be read.
    pub mode: Option<PolicyMode>,
    /// The counters of Orbit's own table, the host floor first.
    pub rules: Section<RuleCounter>,
    /// The callers seen on the WireGuard interface, the latest first.
    pub flows: Flows,
    /// The sockets that accept traffic from another machine.
    pub listeners: Section<Listener>,
    /// The published ports of running Docker containers.
    pub docker_ports: Section<PublishedPort>,
    /// The lines of `ufw status numbered`.
    pub ufw_rules: Section<String>,
    /// The temporary grants the kernel holds open now. None from an agent from before this section.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grants: Option<Section<Grant>>,
    /// The WireGuard UDP ports the node's policy admits from everywhere.
    #[serde(default, skip_serializing_if = "WireguardPorts::is_unsupported")]
    pub wireguard_ports: WireguardPorts,
}

/// What a node says of the WireGuard UDP ports its policy admits from everywhere: the hub's, or the one of a hub switch under way.
/// On the wire it is a list, null for [`Self::Unread`], and no member at all for [`Self::Unsupported`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "Option<Vec<u16>>", into = "Option<Vec<u16>>")]
pub enum WireguardPorts {
    /// These. Any other node than a hub admits none.
    Admitted(Vec<u16>),
    /// The policy could not be read.
    Unread,
    /// The agent is from before this member.
    #[default]
    Unsupported,
}

impl WireguardPorts {
    /// The ports, when the node told them.
    #[must_use]
    pub fn told(&self) -> Option<&[u16]> {
        match self {
            Self::Admitted(ports) => Some(ports),
            Self::Unread | Self::Unsupported => None,
        }
    }

    fn is_unsupported(&self) -> bool {
        *self == Self::Unsupported
    }
}

impl From<Option<Vec<u16>>> for WireguardPorts {
    fn from(ports: Option<Vec<u16>>) -> Self {
        ports.map_or(Self::Unread, Self::Admitted)
    }
}

impl From<WireguardPorts> for Option<Vec<u16>> {
    fn from(ports: WireguardPorts) -> Self {
        match ports {
            WireguardPorts::Admitted(ports) => Some(ports),
            WireguardPorts::Unread | WireguardPorts::Unsupported => None,
        }
    }
}

impl Audit {
    /// Cuts the lists so that every form of the reply stays below [`MAX_REPLY_BYTES`], and marks those it cut.
    pub fn fit(&mut self) {
        let others = self.rules.fit(MAX_RULES)
            + self.listeners.fit(MAX_LISTENERS)
            + self.docker_ports.fit(MAX_DOCKER_PORTS)
            + self.ufw_rules.fit(MAX_UFW_RULES)
            + self
                .grants
                .as_mut()
                .map_or(0, |grants| grants.fit(MAX_GRANTS));
        let left = MAX_ENTRY_BYTES.saturating_sub(others);
        self.flows.section.fit((MAX_FLOWS, left));
    }
}

/// The packets the rules of one name counted in one chain since the table was last loaded. Each change to the
/// firewall loads the table again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleCounter {
    /// `input` or `forward`.
    pub chain: String,
    /// The rules' name in the table, such as `floor:wireguard-if` or `orbit:rule-12`.
    pub comment: String,
    /// The sum over the rules with this name; none when none of them counts.
    pub packets: Option<u64>,
}

/// The observed flows and what the node recorded them with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Flows {
    #[serde(flatten)]
    pub section: Section<Flow>,
    /// Since when the node records flows; none unless they were read.
    pub observed_since: Option<DateTime<Utc>>,
    /// Whether the node has no room for another flow, so new callers go unseen.
    pub full: bool,
}

/// TCP or UDP.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Protocol {
    Tcp,
    Udp,
}

/// Where a flow ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlowPath {
    /// The node itself.
    Host,
    /// A container's published port.
    Docker,
}

/// One peer and the address and port it reached.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Flow {
    pub source: Ipv4Addr,
    pub destination: Ipv4Addr,
    /// The port the peer used: for a container its published port.
    pub port: u16,
    pub protocol: Protocol,
    /// The WireGuard interface the packets came in on.
    pub interface: String,
    pub path: FlowPath,
    /// Packets in conntrack state `new`, retransmissions and unanswered UDP included. Not a number of connections.
    pub new_state_packets: u64,
    /// When the last of those packets came.
    pub last_seen: DateTime<Utc>,
}

/// One temporary grant: TCP from one peer to one of the node's addresses and ports, on the interface that holds it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Grant {
    pub interface: String,
    pub source: Ipv4Addr,
    pub destination: Ipv4Addr,
    pub port: u16,
    /// When the kernel ends it. None for one that stays until its owner releases it.
    pub until: Option<DateTime<Utc>>,
}

/// One TCP listener or unconnected UDP socket on an address other machines can reach.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Listener {
    pub protocol: Protocol,
    pub address: IpAddr,
    pub port: u16,
    /// The name in `/proc/<pid>/comm`; none for a socket of the kernel itself, such as WireGuard's.
    pub process: Option<String>,
}

/// One port a running container publishes on the node.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PublishedPort {
    /// The container's name.
    pub name: String,
    pub image: String,
    pub host_address: IpAddr,
    pub host_port: u16,
    pub container_port: u16,
    pub protocol: Protocol,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_section_that_was_not_read_has_no_list() {
        assert_eq!(
            serde_json::to_value(Section::<String>::error("firewall_audit.timed_out")).unwrap(),
            serde_json::json!({
                "status": "error", "error_code": "firewall_audit.timed_out", "items": null, "truncated": false
            })
        );
        let flows = Flows {
            section: Section::ok(Vec::new(), false),
            observed_since: Some("2026-12-28T10:00:00Z".parse().unwrap()),
            full: false,
        };
        let wire = serde_json::to_value(&flows).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({
                "status": "ok", "error_code": null, "items": [], "truncated": false,
                "observed_since": "2026-12-28T10:00:00Z", "full": false
            })
        );
        assert_eq!(serde_json::from_value::<Flows>(wire).unwrap(), flows);
    }

    #[test]
    fn a_section_keeps_what_fits_as_mcp_serves_it() {
        let mut short = Section::ok(vec![1u8; 600], false);
        assert_eq!(short.fit((512, 4096)), 1024);
        assert_eq!((short.items.unwrap().len(), short.truncated), (512, true));
        let mut whole = Section::ok(vec![1u8; 512], false);
        whole.fit((512, 1024));
        assert_eq!((whole.items.unwrap().len(), whole.truncated), (512, false));
        // `"a\"b"` is `\"a\\\"b\"` inside another string: 10 bytes and a comma.
        let mut quoted = Section::ok(vec!["a\"b".to_owned(); 3], false);
        assert_eq!(quoted.fit((3, 32)), 22);
        assert_eq!((quoted.items.unwrap().len(), quoted.truncated), (2, true));
        let mut unread = Section::<u8>::error("firewall_audit.read_failed");
        assert_eq!(unread.fit((1, 1)), 0);
        assert_eq!(unread, Section::error("firewall_audit.read_failed"));
    }

    fn quiet() -> Audit {
        Audit {
            mode: Some(PolicyMode::Enforce),
            rules: Section::ok(Vec::new(), false),
            flows: Flows {
                section: Section::ok(Vec::new(), false),
                observed_since: None,
                full: false,
            },
            listeners: Section::ok(Vec::new(), false),
            docker_ports: Section::without(Status::Absent),
            ufw_rules: Section::without(Status::Absent),
            grants: None,
            wireguard_ports: WireguardPorts::Unsupported,
        }
    }

    #[test]
    fn an_answer_of_an_older_agent_without_grants_still_reads() {
        let older = serde_json::to_value(quiet()).unwrap();
        for member in ["grants", "wireguard_ports"] {
            assert_eq!(older.get(member), None);
        }
        let read: Audit = serde_json::from_value(older).unwrap();
        assert_eq!(read, quiet());
        // A read that found none, and one that failed, both say so.
        let mut none = quiet();
        none.grants = Some(Section::ok(Vec::new(), false));
        none.wireguard_ports = WireguardPorts::Admitted(Vec::new());
        let mut failed = quiet();
        failed.grants = Some(Section::error("firewall_audit.read_failed"));
        failed.wireguard_ports = WireguardPorts::Unread;
        for (audit, ports) in [(none, "[]"), (failed, "null")] {
            let wire = serde_json::to_value(&audit).unwrap();
            assert_eq!(wire["wireguard_ports"].to_string(), ports);
            assert!(wire.get("wireguard_ports").is_some());
            assert_eq!(serde_json::from_value::<Audit>(wire).unwrap(), audit);
        }
    }

    #[test]
    fn a_long_list_of_grants_is_cut_and_says_so() {
        let grant = |n: u16| Grant {
            interface: "orbit".into(),
            source: [10, 44, 0, 6].into(),
            destination: [10, 44, 0, 5].into(),
            port: n,
            until: None,
        };
        for (count, kept) in [(128, 128), (129, 128)] {
            let mut audit = quiet();
            audit.grants = Some(Section::ok((1..=count).map(grant).collect(), false));
            audit.fit();
            let grants = audit.grants.unwrap();
            assert_eq!(grants.items.unwrap().len(), kept);
            assert_eq!(grants.truncated, count > 128);
        }
    }
}
