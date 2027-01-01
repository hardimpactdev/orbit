//! The firewall snapshot the Hub sends a node, and the policy and table a node reports.

use std::collections::BTreeSet;
use std::net::Ipv4Addr;
use std::num::NonZeroU16;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub mod audit;
pub mod confirm;
pub mod exposure;
mod snapshot;
pub mod switch;
pub mod ufw;

pub use snapshot::{Applied, Apply, Digest, PARAM as SNAPSHOT_PARAM, Retire, Snapshot};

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

/// The answer of `firewall.list`: the node's rules and table, and the snapshot they come from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub table: String,
    pub present: bool,
    pub in_sync: bool,
    pub rules: Vec<FirewallRule>,
    pub live: Vec<LiveRule>,
    /// The last snapshot the node applied. None from an agent that takes no snapshots, or before its first one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied: Option<Applied>,
    /// The TCP ports that the table keeps for SSH: a strict one opens them to the `admin` set alone, whatever a rule or an
    /// exposure says. None from an agent that does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_ports: Option<BTreeSet<u16>>,
    /// The mode of the last confirmed table, whatever a pending one gives. None before there is one, and from an agent
    /// without [`crate::FIREWALL_UFW_RETIRE_CAPABILITY`], which reports no [`Self::retirement`] either.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<PolicyMode>,
    /// The access of the last confirmed table, whatever a pending one gives. None from an agent without
    /// [`crate::FIREWALL_ACCESS_CAPABILITY`], which reports none of the members below either.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<exposure::Access>,
    /// The last switch of the access that the node began. None before the first one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub switch: Option<switch::Progress>,
    /// The last retirement of `ufw` that the node began. None before the first one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retirement: Option<switch::Retirement>,
    /// Where the node stands with a table that differs from its last confirmed one, as [`FirewallState::unconfirmed`]. One that was put back
    /// leaves the node at rest, so nothing else here tells of it. None also from an agent that does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unconfirmed: Option<Unconfirmed>,
    /// A changed table is on record that is neither kept nor put back yet, also one that a crash left behind.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pending: bool,
    /// Another change of the firewall had its turn while this was read, so it may be out of date already and proves nothing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub busy: bool,
}

impl Report {
    /// Whether the node read all of this at rest, between two changes of its firewall.
    #[must_use]
    pub const fn is_stable(&self) -> bool {
        !self.busy && !self.pending
    }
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
///
/// The firewall types refuse a member they do not know, unlike the other wire types. A member a newer Hub adds to a rule
/// narrows it (an interface, a destination); an agent that ignored it would open more than the operator asked for.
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
#[derive(Debug, Clone, PartialEq, Eq)]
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
#[serde(deny_unknown_fields)]
pub struct ClusterLanAllow {
    /// Private IPv4 address of the peer or Cluster Router.
    pub source: Ipv4Addr,
    /// TCP or UDP.
    pub protocol: ClusterLanProtocol,
    /// Host destination port.
    pub port: NonZeroU16,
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
    /// names none ([`BUS_PORT`]), and neither does a
    /// [`Snapshot`]: an agent from before the message bus refuses one with a member it does not know.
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirewallState {
    /// The persisted mode used to render the Orbit table.
    pub mode: PolicyMode,
    /// The mode indicated by the external firewall probe, when the probe succeeded. While the node retires `ufw` it is the
    /// confirmed one: `ufw` is off on purpose then, and no reason to change the mode.
    pub detected_mode: Option<PolicyMode>,
    /// Hub transport ports persisted by the agent, when it has received configuration.
    pub transport_ports: Option<TransportPorts>,
    /// Whether the live kernel table matches the local configuration and rules, when readable.
    pub in_sync: Option<bool>,
    /// The node's local WireGuard UDP listen port from its `wg-quick` config, when configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wireguard_listen_port: Option<NonZeroU16>,
    /// The last snapshot the node applied. None from an agent that takes no snapshots, or before its first one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied: Option<Applied>,
    /// Where the node stands with a table that differs from its last confirmed one, which every other field describes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unconfirmed: Option<Unconfirmed>,
    /// The emergency opening an operator started on the node's console, while the kernel holds it open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emergency_open: Option<EmergencyOpen>,
    /// The Instances whose split worker release holds a grant that the Hub has yet to settle
    /// ([`crate::production::SplitCutoverPhase::SettleGrants`]).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub unsettled: BTreeSet<u64>,
    /// Access was taken away, and the node could not yet end the connections it had let in. The agent tries it again with
    /// its next change or start.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub revoking: bool,
    /// The TCP ports that the table keeps for SSH: a strict one opens them to the `admin` set alone, whatever a rule or an
    /// exposure says. None from an agent that does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_ports: Option<BTreeSet<u16>>,
    /// The unit that loads the confirmed table before the node's network starts. None on a shared host, which has none.
    /// An enforcing node whose agent reports none counts as without it: that agent is from before the unit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot: Option<BootUnit>,
    /// The access of the last confirmed table, as [`Report::access`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<exposure::Access>,
    /// The last switch of the access that the node began, as [`Report::switch`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub switch: Option<switch::Progress>,
    /// The last retirement of `ufw` that the node began, as [`Report::retirement`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retirement: Option<switch::Retirement>,
}

/// The systemd unit that loads the confirmed table before the node's network starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootUnit {
    /// Whether the next boot runs it.
    pub state: BootUnitState,
    /// Why it failed when this boot ran it. The agent loaded the table instead when it started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
}

impl From<BootUnitState> for BootUnit {
    fn from(state: BootUnitState) -> Self {
        Self {
            state,
            failure: None,
        }
    }
}

/// Whether the next boot of a node runs its [`BootUnit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BootUnitState {
    /// It is installed as this agent writes it, and enabled.
    Enabled,
    /// It is installed, and systemd does not run it at boot.
    Disabled,
    /// It is not installed as this agent writes it.
    Missing,
    /// The agent could not find out.
    #[serde(other)]
    Unknown,
}

/// A table that the node's facts or orders ask for and the Hub has not confirmed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Unconfirmed {
    /// The agent has yet to try it.
    Untried,
    /// It is loaded and waits for the Hub. Or it is confirmed, and `ufw` still has to delete rules that it takes away:
    /// until then `applied` names the former snapshot.
    Waiting,
    /// It was tried, and the confirmed table is back. The agent tries it again only when an order asks for it.
    Reverted,
}

/// An emergency opening of the node's firewall.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmergencyOpen {
    /// When it closes by itself. None when the node holds no record of who opened it.
    pub until: Option<DateTime<Utc>>,
}

impl FirewallState {
    /// Whether the node needs a converge: its table, its mode or an unconfirmed change.
    pub fn needs_reconcile(&self) -> bool {
        self.detected_mode.is_some_and(|mode| mode != self.mode)
            || self.in_sync != Some(true)
            || self.unconfirmed.is_some()
    }

    /// Whether the agent has something to do by itself: load the confirmed table again, or try a changed one once. A
    /// waiting one counts too: it is another change's, which has its turn, or one that a crash left behind. So do
    /// connections that lost their access and may still run.
    pub fn repairs_itself(&self) -> bool {
        self.in_sync != Some(true)
            || self.revoking
            || matches!(
                self.unconfirmed,
                Some(Unconfirmed::Untried | Unconfirmed::Waiting)
            )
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
        let encoded = serde_json::to_value(&legacy).unwrap();
        assert!(encoded.get("wireguard_listen_port").is_none());

        let with_port = FirewallState {
            wireguard_listen_port: NonZeroU16::new(34106),
            ..legacy
        };
        let encoded = serde_json::to_value(&with_port).unwrap();
        assert_eq!(encoded["wireguard_listen_port"], 34106);
        assert_eq!(
            serde_json::from_value::<FirewallState>(encoded).unwrap(),
            with_port
        );
    }

    #[test]
    fn a_report_without_the_boot_unit_still_reads_and_the_unit_asks_for_no_converge() {
        let earlier = serde_json::json!({
            "mode": "enforce", "detected_mode": "enforce", "transport_ports": null, "in_sync": true
        });
        let state: FirewallState = serde_json::from_value(earlier).unwrap();
        assert_eq!(state.boot, None);
        assert!(serde_json::to_value(&state).unwrap().get("boot").is_none());

        for (unit, encoded) in [
            (
                BootUnitState::Enabled.into(),
                serde_json::json!({"state": "enabled"}),
            ),
            (
                BootUnit {
                    state: BootUnitState::Disabled,
                    failure: Some("firewall.store_failed: synthetic".into()),
                },
                serde_json::json!({"state": "disabled", "failure": "firewall.store_failed: synthetic"}),
            ),
        ] {
            let reported = FirewallState {
                boot: Some(unit),
                ..state.clone()
            };
            let value = serde_json::to_value(&reported).unwrap();
            assert_eq!(value["boot"], encoded);
            assert_eq!(
                serde_json::from_value::<FirewallState>(value).unwrap(),
                reported
            );
            assert!(!reported.needs_reconcile() && !reported.repairs_itself());
        }
        // A state that a newer agent names says nothing to this reader, and keeps the rest of the report.
        let newer: BootUnit =
            serde_json::from_value(serde_json::json!({"state": "later"})).unwrap();
        assert_eq!(newer.state, BootUnitState::Unknown);
    }

    #[test]
    fn a_report_of_an_earlier_agent_says_nothing_about_access_and_a_new_one_round_trips() {
        use exposure::Access;
        use switch::{Failure, Phase, Progress};

        let digest = "ab".repeat(32);
        let listed = serde_json::json!({
            "table": "orbit_firewall", "present": true, "in_sync": true, "rules": [], "live": [],
            "applied": {"revision": 4, "digest": digest}
        });
        let state = serde_json::json!({
            "mode": "enforce", "detected_mode": "enforce", "transport_ports": null, "in_sync": true
        });
        let earlier: Report = serde_json::from_value(listed.clone()).unwrap();
        assert_eq!((earlier.access, &earlier.switch), (None, &None));
        assert!(earlier.is_stable() && earlier.unconfirmed.is_none());
        // Nothing of it is sent when there is nothing to say, so an earlier Hub reads the same.
        assert_eq!(serde_json::to_value(&earlier).unwrap(), listed);
        let earlier_state: FirewallState = serde_json::from_value(state.clone()).unwrap();
        assert_eq!((earlier_state.access, &earlier_state.switch), (None, &None));

        let progress = Progress {
            order: "firewall-switch-1".into(),
            candidate: Applied {
                revision: 5,
                digest: digest.parse().unwrap(),
            },
            access: Access::Strict,
            phase: Phase::Reverted,
            failure: Some(Failure {
                code: "firewall.unconfirmed".into(),
                reason: "no answer".into(),
            }),
        };
        let encoded = serde_json::json!({
            "order": "firewall-switch-1", "candidate": {"revision": 5, "digest": digest},
            "access": "strict", "phase": "reverted",
            "failure": {"code": "firewall.unconfirmed", "reason": "no answer"}
        });
        let report = Report {
            access: Some(Access::Legacy),
            switch: Some(progress.clone()),
            unconfirmed: Some(Unconfirmed::Reverted),
            pending: true,
            busy: true,
            ..earlier
        };
        let value = serde_json::to_value(&report).unwrap();
        assert_eq!(value["access"], "legacy");
        assert_eq!(value["switch"], encoded);
        assert_eq!(value["unconfirmed"], "reverted");
        assert!(value["pending"] == true && value["busy"] == true);
        assert_eq!(serde_json::from_value::<Report>(value).unwrap(), report);
        assert!(!report.is_stable());
        let told = FirewallState {
            access: Some(Access::Legacy),
            switch: Some(progress),
            ..earlier_state
        };
        let value = serde_json::to_value(&told).unwrap();
        assert_eq!(value["switch"], encoded);
        assert_eq!(
            serde_json::from_value::<FirewallState>(value).unwrap(),
            told
        );
        assert!(!told.needs_reconcile());
        // What only a later agent knows keeps the rest of the report.
        let phase: Phase = serde_json::from_value("later".into()).unwrap();
        assert_eq!(phase, Phase::Unknown);
    }

    #[test]
    fn a_report_names_the_mode_and_the_retirement_only_when_the_agent_knows_them() {
        use switch::{Failure, Phase, Retirement};

        let digest = "ab".repeat(32);
        let listed = serde_json::json!({
            "table": "orbit_firewall", "present": true, "in_sync": true, "rules": [], "live": []
        });
        let state = serde_json::json!({
            "mode": "coexist", "detected_mode": "coexist", "transport_ports": null, "in_sync": true
        });
        let earlier: Report = serde_json::from_value(listed.clone()).unwrap();
        assert_eq!((earlier.mode, &earlier.retirement), (None, &None));
        assert_eq!(serde_json::to_value(&earlier).unwrap(), listed);
        let earlier_state: FirewallState = serde_json::from_value(state.clone()).unwrap();
        assert_eq!(earlier_state.retirement, None);
        assert_eq!(serde_json::to_value(&earlier_state).unwrap(), state);

        let retirement = Retirement {
            order: "ufw-retire-1".into(),
            candidate: Applied {
                revision: 5,
                digest: digest.parse().unwrap(),
            },
            phase: Phase::Pending,
            failure: Some(Failure {
                code: "firewall.ufw_restore_failed".into(),
                reason: "synthetic".into(),
            }),
        };
        let encoded = serde_json::json!({
            "order": "ufw-retire-1", "candidate": {"revision": 5, "digest": digest}, "phase": "pending",
            "failure": {"code": "firewall.ufw_restore_failed", "reason": "synthetic"}
        });
        let report = Report {
            mode: Some(PolicyMode::Coexist),
            retirement: Some(retirement.clone()),
            pending: true,
            ..earlier
        };
        let value = serde_json::to_value(&report).unwrap();
        assert_eq!(
            (&value["mode"], &value["retirement"]),
            (&"coexist".into(), &encoded)
        );
        assert_eq!(serde_json::from_value::<Report>(value).unwrap(), report);
        assert!(!report.is_stable());
        let told = FirewallState {
            retirement: Some(retirement),
            ..earlier_state
        };
        let value = serde_json::to_value(&told).unwrap();
        assert_eq!(value["retirement"], encoded);
        assert_eq!(
            serde_json::from_value::<FirewallState>(value).unwrap(),
            told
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
