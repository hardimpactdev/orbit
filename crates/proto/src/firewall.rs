//! Firewall rule orders and the transport configuration and policy reported by a node.

use std::num::NonZeroU16;

use serde::{Deserialize, Serialize};

pub use orbit_firewall::policy::PolicyMode;
pub use orbit_firewall::rules::{IdentityInput, RuleInput};
pub use orbit_firewall::store::Report;

/// A Gateway request to add, change, or remove one operator rule.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Mutation<T> {
    pub rule: T,
}

/// The Gateway's transport ports, sent with node configuration and persisted by the agent.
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
}

impl TransportPorts {
    /// The floor for a node that has yet to receive transport configuration.
    pub fn bootstrap(agent_nats: NonZeroU16) -> Self {
        Self {
            nats: NonZeroU16::new(4222).expect("the default client NATS port is nonzero"),
            agent_nats,
            realtime: None,
            wireguard: None,
        }
    }
}

/// The local firewall configuration and the latest check of its external owner and kernel table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirewallState {
    /// The persisted mode used to render the Orbit table.
    pub mode: PolicyMode,
    /// The mode indicated by the external firewall probe, when the probe succeeded.
    pub detected_mode: Option<PolicyMode>,
    /// Gateway transport ports persisted by the agent, when it has received configuration.
    pub transport_ports: Option<TransportPorts>,
    /// Whether the live kernel table matches the local configuration and rules, when readable.
    pub in_sync: Option<bool>,
}

impl FirewallState {
    /// Whether the observer found a mismatch that the local firewall can repair.
    pub fn needs_reconcile(self) -> bool {
        self.detected_mode.is_some_and(|mode| mode != self.mode) || self.in_sync != Some(true)
    }
}
