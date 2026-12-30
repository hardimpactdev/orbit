//! What a strict firewall opens, and to whom: named source sets and exact exposures.

use std::net::Ipv4Addr;
use std::num::NonZeroU16;

use serde::{Deserialize, Serialize};

pub use super::audit::{FlowPath as Path, Protocol};

/// The source set whose members reach SSH over WireGuard on a strict node.
pub const ADMIN_SET: &str = "admin";

/// What a node's own policy opens beside the operator rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    /// WireGuard whole, SSH, and the ports of the node's roles. Source sets and exposures count for nothing.
    #[default]
    Legacy,
    /// SSH over WireGuard for the members of [`ADMIN_SET`], and the exposures.
    Strict,
}

impl Access {
    /// The access's name on the wire and in the Hub's records.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Legacy => "legacy",
            Self::Strict => "strict",
        }
    }
}

/// Where traffic comes in. An interface can be in two zones, or in none: strict opens nothing on that one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Zone {
    /// The fleet's WireGuard interface.
    Wireguard,
    /// The Instance bridge.
    Incus,
    /// The interface that holds the node's recorded LAN address.
    ClusterLan,
    /// The interface of the default route, for IPv4 and IPv6 each its own.
    Wan,
}

impl Zone {
    /// The zone's name on the wire.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Wireguard => "wireguard",
            Self::Incus => "incus",
            Self::ClusterLan => "cluster_lan",
            Self::Wan => "wan",
        }
    }
}

/// Who may use an exposure: `"any"`, or `{"set": "<name>"}`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// Every address in the zone.
    Any,
    /// The members of this source set.
    Set(String),
}

/// The address the client used: `"any"`, or `{"address": "<IPv4>"}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Destination {
    /// Every address of the node, IPv6 included.
    Any,
    /// This address.
    Address(Ipv4Addr),
}

/// One port a strict node opens. It only allows, and an operator's deny comes before it.
///
/// It refuses a member it does not know, and has no optional one: each narrows what it opens.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Exposure {
    /// Its identity on the node, and its name in the table (`floor:expose-<name>`).
    pub name: String,
    pub zone: Zone,
    pub source: Source,
    pub destination: Destination,
    /// The port the client used: for a container its published port.
    pub port: NonZeroU16,
    pub protocol: Protocol,
    /// Whether the node itself answers, or a container behind Docker's DNAT.
    pub path: Path,
}
