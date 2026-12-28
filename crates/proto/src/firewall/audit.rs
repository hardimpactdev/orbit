//! The reply of `firewall.audit`: who reached what over WireGuard, and what listens on the node.
//!
//! Each section has its own status, so one failed read never hides the others and never looks like an empty list.

use std::net::{IpAddr, Ipv4Addr};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::PolicyMode;

/// The most bytes of the whole reply as JSON.
pub const MAX_REPLY_BYTES: usize = 512 * 1024;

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
}
