//! Firewall rule orders and the transport configuration and policy reported by a node.

use std::net::Ipv4Addr;
use std::num::NonZeroU16;

use serde::{Deserialize, Serialize};

pub mod audit;

/// Whether Orbit enforces default-drop host policy or coexists alongside an external active firewall.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum PolicyMode {
    /// Layered coexistence mode (shared host with an active external firewall): `input` and `forward` keep
    /// `policy accept`, and the table is removed when there are no operator rules.
    #[default]
    Coexist,
    /// Pure Orbit node: `input` and `forward` enforce `policy drop`, and the table stays loaded with Orbit's floor
    /// and role rules even when there are no operator rules.
    Enforce,
}

impl PolicyMode {
    /// The mode's name in node state and drift.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Coexist => "coexist",
            Self::Enforce => "enforce",
        }
    }
}

/// The input of `firewall.allow` and `firewall.deny`.
///
/// The firewall types refuse a member they do not know, unlike the other wire types. A member a
/// newer Hub adds to a rule narrows it (an interface, a destination); an agent that ignored it
/// would open more than the operator asked for. Such a rule fails until the agent knows the member.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuleInput {
    pub id: u64,
    pub port: String,
    pub protocol: String,
    pub source: String,
}

/// The input of `firewall.remove`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdentityInput {
    pub port: String,
    pub protocol: String,
    pub source: String,
}

/// The firewall state reported by the node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub table: String,
    pub present: bool,
    pub in_sync: bool,
    pub rules: Vec<FirewallRule>,
    pub live: Vec<LiveRule>,
}

/// Allow or deny.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// Let the traffic through this table.
    Allow,
    /// Drop the traffic.
    Deny,
}

/// `tcp`, `udp`, or `any` for both.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Transport {
    /// TCP only.
    Tcp,
    /// UDP only.
    Udp,
    /// Both.
    Any,
}

/// One operator rule on the node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FirewallRule {
    /// The Hub's id of the rule: its creation order, and its name in the table (`orbit:rule-<id>`).
    pub id: u64,
    /// Allow or deny.
    pub action: Verdict,
    /// One port or a range `first:last`.
    pub port: String,
    /// `tcp`, `udp` or `any`.
    pub protocol: Transport,
    /// `any`, an address, or a CIDR, in canonical form.
    pub source: String,
}

/// A rule's identity: port, protocol and source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    /// One port or a range `first:last`.
    pub port: String,
    /// `tcp`, `udp` or `any`.
    pub protocol: Transport,
    /// `any`, an address, or a CIDR, in canonical form.
    pub source: String,
}

impl FirewallRule {
    /// The rule's identity.
    #[must_use]
    pub fn identity(&self) -> Identity {
        Identity {
            port: self.port.clone(),
            protocol: self.protocol,
            source: self.source.clone(),
        }
    }

    /// The table's name for the rule.
    #[must_use]
    pub fn comment(&self) -> String {
        format!("orbit:rule-{}", self.id)
    }
}

/// One live rule, read back from its expressions: the shape the Hub's live view compares.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveRule {
    /// `allow` or `deny`.
    pub action: String,
    /// `tcp`, `udp` or `any`.
    pub protocol: String,
    /// The destination port, `first:last`, or `any`.
    pub port: String,
    /// The destination address or CIDR, or `any`.
    pub destination: String,
    /// The source port, or `any`.
    pub source_port: String,
    /// The source address or CIDR, or `any`.
    pub source: String,
    /// `in` or `fwd`.
    pub direction: String,
    /// The input interface.
    pub in_interface: Option<String>,
    /// The output interface.
    pub out_interface: Option<String>,
    /// `v4`, `v6`, or none for both.
    pub family: Option<String>,
    /// The rule's comment.
    pub comment: String,
}

/// A Hub request to add, change, or remove one operator rule.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Mutation<T> {
    pub rule: T,
}

/// TCP or UDP for a Cluster LAN allow rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClusterLanProtocol {
    /// TCP (e.g. Cluster Router -> member Caddy).
    Tcp,
    /// UDP (e.g. Cluster peer -> member WireGuard).
    Udp,
}

impl ClusterLanProtocol {
    /// The lowercase protocol name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
        }
    }
}

/// One inbound allow rule for a Cluster member over a private IPv4 LAN (`/32` source).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ClusterLanAllow {
    /// Private IPv4 address of the peer or Cluster Router.
    pub source: Ipv4Addr,
    /// TCP or UDP.
    pub protocol: ClusterLanProtocol,
    /// Host destination port.
    pub port: NonZeroU16,
}

/// The input of `firewall.cluster_lan`: the node's complete desired Cluster LAN allow list.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterLanRules {
    #[serde(default)]
    pub allows: Vec<ClusterLanAllow>,
}

/// The Hub's transport ports, sent with node configuration and persisted by the agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransportPorts {
    /// The client NATS listener.
    pub nats: NonZeroU16,
    /// The agent NATS listener, which can differ from the client listener.
    pub agent_nats: NonZeroU16,
    /// The NATS WebSocket listener when configured.
    pub realtime: Option<NonZeroU16>,
    /// The WireGuard UDP listener.
    pub wireguard: Option<NonZeroU16>,
    /// Whether the broker runs apart from the Hub's host (its owner is `external`), as after a `nats` relocation's
    /// cutover. The Hub's role then keeps only the client `nats` port: the agent and WebSocket broker ports are the
    /// `nats` node's.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub broker_external: bool,
    /// The TCP port a node's agent serves staged artifacts to its peers on, open to a transfer's destination while the
    /// transfer runs. A Hub or an agent from before the bulk lane names none ([`BULK_PEER_PORT`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bulk: Option<NonZeroU16>,
    /// The UDP port the `bus` node's message bus (`orbit-bus`) listens on. A Hub or an agent from before the message bus
    /// names none ([`BUS_PORT`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bus: Option<NonZeroU16>,
}

/// The default of [`TransportPorts::bulk`].
pub const BULK_PEER_PORT: NonZeroU16 = NonZeroU16::new(4460).expect("4460 is nonzero");

/// The default of [`TransportPorts::bus`]: the port the message bus's own protocol names (`orbit_bus_proto::PORT`, which
/// the Hub checks at compile time).
pub const BUS_PORT: NonZeroU16 = NonZeroU16::new(4470).expect("4470 is nonzero");

impl TransportPorts {
    /// The floor for a node that has yet to receive transport configuration.
    pub fn bootstrap(agent_nats: NonZeroU16) -> Self {
        Self {
            nats: NonZeroU16::new(4222).expect("the default client NATS port is nonzero"),
            agent_nats,
            realtime: None,
            wireguard: None,
            broker_external: false,
            bulk: None,
            bus: None,
        }
    }

    /// Whether a node that reports `reported` holds these ports. An agent from before the bulk lane or the message bus
    /// drops [`Self::bulk`] or [`Self::bus`], so a report without one says nothing about that port.
    #[must_use]
    pub fn held_as(self, reported: Self) -> bool {
        Self {
            bulk: reported.bulk.and(self.bulk),
            bus: reported.bus.and(self.bus),
            ..self
        } == reported
    }
}

/// The local firewall configuration and the latest check of its external owner and kernel table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirewallState {
    /// The persisted mode used to render the Orbit table.
    pub mode: PolicyMode,
    /// The mode indicated by the external firewall probe, when the probe succeeded.
    pub detected_mode: Option<PolicyMode>,
    /// Hub transport ports persisted by the agent, when it has received configuration.
    pub transport_ports: Option<TransportPorts>,
    /// Whether the live kernel table matches the local configuration and rules, when readable.
    pub in_sync: Option<bool>,
    /// The node's local WireGuard UDP listen port from its `wg-quick` config, when configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wireguard_listen_port: Option<NonZeroU16>,
}

impl FirewallState {
    /// Whether the observer found a mismatch that the local firewall can repair.
    pub fn needs_reconcile(self) -> bool {
        self.detected_mode.is_some_and(|mode| mode != self.mode) || self.in_sync != Some(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn firewall_state_wireguard_listen_port_is_optional_and_round_trips() {
        let legacy: FirewallState = serde_json::from_value(serde_json::json!({
            "mode": "enforce",
            "detected_mode": "enforce",
            "transport_ports": null,
            "in_sync": true
        }))
        .unwrap();
        assert_eq!(legacy.wireguard_listen_port, None);
        let encoded = serde_json::to_value(legacy).unwrap();
        assert!(encoded.get("wireguard_listen_port").is_none());

        let with_port = FirewallState {
            wireguard_listen_port: NonZeroU16::new(34106),
            ..legacy
        };
        let encoded = serde_json::to_value(with_port).unwrap();
        assert_eq!(encoded["wireguard_listen_port"], 34106);
        assert_eq!(
            serde_json::from_value::<FirewallState>(encoded).unwrap(),
            with_port
        );
    }

    #[test]
    fn transport_ports_without_the_bulk_port_still_decode_and_encode_the_same() {
        let legacy = serde_json::json!({
            "nats": 4222, "agent_nats": 4223, "realtime": null, "wireguard": 51820
        });
        let ports: TransportPorts = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(ports.bulk, None);
        assert_eq!(serde_json::to_value(ports).unwrap(), legacy);

        let new = TransportPorts {
            bulk: Some(BULK_PEER_PORT),
            ..ports
        };
        let encoded = serde_json::to_value(new).unwrap();
        assert_eq!(
            encoded,
            serde_json::json!({
                "nats": 4222, "agent_nats": 4223, "realtime": null, "wireguard": 51820, "bulk": 4460
            })
        );
        assert_eq!(
            serde_json::from_value::<TransportPorts>(encoded.clone()).unwrap(),
            new
        );

        // An agent that knows no bulk port reads the ports it knows.
        #[derive(Deserialize)]
        struct Earlier {
            nats: NonZeroU16,
            agent_nats: NonZeroU16,
        }
        let earlier: Earlier = serde_json::from_value(encoded).unwrap();
        assert_eq!(
            (earlier.nats, earlier.agent_nats),
            (new.nats, new.agent_nats)
        );
    }

    /// An agent from before the message bus, which needs `nats` and `agent_nats`, reads the ports of a newer Hub, and one
    /// that knows the bus reads those of an older Hub.
    #[test]
    fn transport_ports_name_the_bus_beside_the_broker() {
        let new = TransportPorts {
            bulk: Some(BULK_PEER_PORT),
            bus: Some(BUS_PORT),
            ..TransportPorts::bootstrap(NonZeroU16::new(4223).unwrap())
        };
        let encoded = serde_json::to_value(new).unwrap();
        assert_eq!(
            encoded,
            serde_json::json!({
                "nats": 4222, "agent_nats": 4223, "realtime": null, "wireguard": null, "bulk": 4460, "bus": 4470
            })
        );
        assert_eq!(
            serde_json::from_value::<TransportPorts>(encoded.clone()).unwrap(),
            new
        );

        #[derive(Debug, PartialEq, Deserialize)]
        struct Earlier {
            nats: NonZeroU16,
            agent_nats: NonZeroU16,
            realtime: Option<NonZeroU16>,
            wireguard: Option<NonZeroU16>,
            #[serde(default)]
            broker_external: bool,
            #[serde(default)]
            bulk: Option<NonZeroU16>,
        }
        let earlier: Earlier = serde_json::from_value(encoded.clone()).unwrap();
        assert_eq!(
            earlier,
            Earlier {
                nats: new.nats,
                agent_nats: new.agent_nats,
                realtime: None,
                wireguard: None,
                broker_external: false,
                bulk: new.bulk,
            }
        );

        let mut older = encoded;
        older.as_object_mut().unwrap().remove("bus");
        let older: TransportPorts = serde_json::from_value(older).unwrap();
        assert_eq!(older, TransportPorts { bus: None, ..new });
        // What the older agent reports back is the configuration it was sent.
        assert!(new.held_as(older));
        for neither in [
            TransportPorts {
                bulk: None,
                ..older
            },
            TransportPorts { bulk: None, ..new },
        ] {
            assert!(new.held_as(neither), "{neither:?}");
        }
        for other in [
            TransportPorts {
                bus: NonZeroU16::new(4471),
                ..new
            },
            TransportPorts {
                agent_nats: new.nats,
                ..older
            },
        ] {
            assert!(!new.held_as(other), "{other:?}");
        }
        // A Hub that names no bus port has nothing for a report to contradict only while the report names none either.
        assert!(!older.held_as(new));
    }

    #[test]
    fn a_report_without_the_bulk_port_is_no_other_configuration() {
        let ports = TransportPorts {
            bulk: Some(BULK_PEER_PORT),
            ..TransportPorts::bootstrap(NonZeroU16::new(4253).unwrap())
        };
        assert!(ports.held_as(ports));
        assert!(ports.held_as(TransportPorts {
            bulk: None,
            ..ports
        }));
        for other in [
            TransportPorts {
                bulk: NonZeroU16::new(4470),
                ..ports
            },
            TransportPorts {
                bulk: None,
                nats: NonZeroU16::new(4333).unwrap(),
                ..ports
            },
        ] {
            assert!(!ports.held_as(other), "{other:?}");
        }
    }
}
