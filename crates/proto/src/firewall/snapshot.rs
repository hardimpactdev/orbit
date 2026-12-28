//! The complete, numbered snapshot of what the Hub decides about one node's firewall ([`crate::action::FIREWALL_APPLY`]).
//!
//! Roles, SSH ports and bridges are no part of it: the agent reads those facts on the node.

use std::fmt;
use std::num::NonZeroU16;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest as _, Sha256};

use super::{ClusterLanAllow, FirewallRule, TransportPorts};

/// The member of an order that configures a node (`node.converge`, `role.add`, `role.remove`, `vpn.converge`) with the
/// node's [`Snapshot`]. An agent that finds it takes the ports from it, not from `transport_ports`.
pub const PARAM: &str = "firewall_snapshot";

/// Everything the Hub decides about a node's firewall.
///
/// It refuses a member it does not know, at every depth: a member a later Hub adds may narrow what a rule opens. The Hub
/// sends such a member only to an agent that announces the matching capability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    /// Rises with every change of the content. The first one is 1.
    pub revision: u64,
    /// The operator rules, by id.
    pub rules: Vec<FirewallRule>,
    /// The Hub's transport ports.
    #[serde(deserialize_with = "KnownPorts::deserialize")]
    pub transport_ports: TransportPorts,
    /// The peers a Cluster member admits over its private LAN, sorted.
    pub cluster_lan: Vec<ClusterLanAllow>,
}

/// [`TransportPorts`] without room for a member this build does not know. Orders that carry the ports on their own stay
/// readable for an older agent.
#[derive(Deserialize)]
#[serde(remote = "TransportPorts", deny_unknown_fields)]
struct KnownPorts {
    nats: NonZeroU16,
    agent_nats: NonZeroU16,
    realtime: Option<NonZeroU16>,
    wireguard: Option<NonZeroU16>,
    #[serde(default)]
    broker_external: bool,
    #[serde(default)]
    bulk: Option<NonZeroU16>,
    #[serde(default)]
    bus: Option<NonZeroU16>,
}

impl Snapshot {
    /// The snapshot `revision` with its content in canonical order.
    #[must_use]
    pub fn new(
        revision: u64,
        mut rules: Vec<FirewallRule>,
        transport_ports: TransportPorts,
        mut cluster_lan: Vec<ClusterLanAllow>,
    ) -> Self {
        rules.sort_by_key(|rule| rule.id);
        cluster_lan.sort_unstable();
        cluster_lan.dedup();
        Self {
            revision,
            rules,
            transport_ports,
            cluster_lan,
        }
    }

    /// The digest of the content. It leaves the revision out, so equal content has one digest whatever its number.
    #[must_use]
    pub fn digest(&self) -> Digest {
        let Self {
            revision: _,
            rules,
            transport_ports,
            cluster_lan,
        } = Self::new(
            self.revision,
            self.rules.clone(),
            self.transport_ports,
            self.cluster_lan.clone(),
        );
        let bytes = serde_json::to_vec(&(rules, transport_ports, cluster_lan))
            .expect("a firewall snapshot serializes");
        Digest(Sha256::digest(bytes).into())
    }

    /// What a node reports once it applied this snapshot.
    #[must_use]
    pub fn applied(&self) -> Applied {
        Applied {
            revision: self.revision,
            digest: self.digest(),
        }
    }
}

/// The SHA-256 of a snapshot's content, lowercase hex on the wire.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Digest([u8; 32]);

impl fmt::Display for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

impl fmt::Debug for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Digest({self})")
    }
}

impl FromStr for Digest {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let invalid = "a firewall digest is 64 lowercase hex digits";
        let hex = |digit: u8| match digit {
            b'0'..=b'9' => Ok(digit - b'0'),
            b'a'..=b'f' => Ok(digit - b'a' + 10),
            _ => Err(invalid),
        };
        let digits: &[u8; 64] = text.as_bytes().try_into().map_err(|_| invalid)?;
        let mut out = [0; 32];
        let (pairs, _) = digits.as_chunks::<2>();
        for (byte, [high, low]) in out.iter_mut().zip(pairs) {
            *byte = (hex(*high)? << 4) | hex(*low)?;
        }
        Ok(Self(out))
    }
}

impl Serialize for Digest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Digest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// The snapshot a node holds, or the one the Hub wants it to hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Applied {
    pub revision: u64,
    pub digest: Digest,
}

impl Applied {
    /// Whether a node that reports this holds something a Hub that issued up to `wanted` never sent it: a higher
    /// revision, or the same one with other content. That Hub was restored from a backup, or is another one.
    #[must_use]
    pub fn conflicts_with(self, wanted: Option<Self>) -> bool {
        wanted.is_none_or(|wanted| {
            self.revision > wanted.revision
                || (self.revision == wanted.revision && self.digest != wanted.digest)
        })
    }
}

/// The input of [`crate::action::FIREWALL_APPLY`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Apply {
    pub snapshot: Snapshot,
    /// The rule an operator adds with this snapshot. The agent checks it against the node's own policy and refuses the
    /// snapshot when that refuses the rule. A rule the node held before is never checked again, so it blocks no other.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adds: Option<u64>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::firewall::{ClusterLanProtocol, Transport, Verdict};

    fn rule(id: u64) -> FirewallRule {
        FirewallRule {
            id,
            action: Verdict::Allow,
            port: format!("{}", 8000 + id),
            protocol: Transport::Tcp,
            source: "any".into(),
        }
    }

    fn allow(last: u8) -> ClusterLanAllow {
        ClusterLanAllow {
            source: [192, 168, 6, last].into(),
            protocol: ClusterLanProtocol::Udp,
            port: NonZeroU16::new(51820).unwrap(),
        }
    }

    fn snapshot() -> Snapshot {
        Snapshot::new(
            3,
            vec![rule(2), rule(1)],
            TransportPorts::bootstrap(NonZeroU16::new(4223).unwrap()),
            vec![allow(12), allow(11), allow(12)],
        )
    }

    #[test]
    fn a_digest_names_the_content_whatever_its_order_or_number() {
        let a = snapshot();
        let mut b = a.clone();
        b.revision = 9;
        b.rules.reverse();
        b.cluster_lan.reverse();
        assert_eq!(a.digest(), b.digest());
        b.rules[0].source = "192.0.2.1".into();
        assert_ne!(a.digest(), b.digest());

        let sent: Snapshot = serde_json::from_value(serde_json::to_value(&a).unwrap()).unwrap();
        assert_eq!(sent, a);
        let applied = a.applied();
        let reported: Applied =
            serde_json::from_value(serde_json::to_value(applied).unwrap()).unwrap();
        assert_eq!(reported, applied);
        for wrong in ["", "AB", &"g".repeat(64), &"A".repeat(64)] {
            assert!(wrong.parse::<Digest>().is_err(), "{wrong}");
        }
    }

    #[test]
    fn unknown_member_is_refused() {
        let sent = json!({"snapshot": snapshot(), "adds": 2});
        assert!(serde_json::from_value::<Apply>(sent.clone()).is_ok());
        for at in [
            "",
            "/snapshot",
            "/snapshot/rules/0",
            "/snapshot/transport_ports",
            "/snapshot/cluster_lan/0",
        ] {
            let mut later = sent.clone();
            later.pointer_mut(at).unwrap()["added_later"] = json!("eth0");
            assert!(serde_json::from_value::<Apply>(later).is_err(), "{at:?}");
        }
    }

    /// This build takes the message bus's port, should a later Hub send it, and leaves no trace of it when there is none.
    #[test]
    fn the_bus_port_is_known_and_optional() {
        let mut named = snapshot();
        assert!(!json!(named).to_string().contains("bus"));
        named.transport_ports.bus = Some(super::super::BUS_PORT);
        let sent: Snapshot = serde_json::from_value(json!(named)).unwrap();
        assert_eq!(sent, named);
        assert_ne!(sent.digest(), snapshot().digest());
    }

    #[test]
    fn a_node_ahead_of_the_hub_or_with_other_content_conflicts() {
        let wanted = snapshot().applied();
        let mut other = snapshot();
        other.rules.pop();
        let at = |revision, digest| Applied { revision, digest };
        assert!(!wanted.conflicts_with(Some(wanted)));
        assert!(!at(2, other.digest()).conflicts_with(Some(wanted)));
        assert!(at(4, wanted.digest).conflicts_with(Some(wanted)));
        assert!(at(3, other.digest()).conflicts_with(Some(wanted)));
        assert!(wanted.conflicts_with(None));
    }
}
