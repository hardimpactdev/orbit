//! The complete, numbered snapshot of what the Hub decides about one node's firewall ([`crate::action::FIREWALL_APPLY`]).
//!
//! Roles, SSH ports and bridges are no part of it: the agent reads those facts on the node.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::net::{IpAddr, Ipv4Addr};
use std::num::NonZeroU16;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest as _, Sha256};

use super::exposure::{Access, Exposure};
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
    /// None means [`Access::Legacy`]. The Hub sends this member and the ones below only to an agent that announces
    /// [`crate::FIREWALL_STRICT_CAPABILITY`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<Access>,
    /// The node's recorded LAN address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lan_address: Option<Ipv4Addr>,
    /// The addresses of each named source set.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub source_sets: BTreeMap<String, BTreeSet<IpAddr>>,
    /// What a strict node opens, sorted by name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exposures: Vec<Exposure>,
    /// The node's own addresses that its peers dial, as transfer tickets name them. The Hub sends them only to an agent
    /// that announces [`crate::FIREWALL_GRANTS_CAPABILITY`].
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub peer_addresses: BTreeSet<Ipv4Addr>,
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
    /// The legacy snapshot `revision` with its content in canonical order.
    #[must_use]
    pub fn new(
        revision: u64,
        rules: Vec<FirewallRule>,
        transport_ports: TransportPorts,
        cluster_lan: Vec<ClusterLanAllow>,
    ) -> Self {
        Self {
            revision,
            rules,
            transport_ports,
            cluster_lan,
            access: None,
            lan_address: None,
            source_sets: BTreeMap::new(),
            exposures: Vec::new(),
            peer_addresses: BTreeSet::new(),
        }
        .canonical()
    }

    /// This snapshot with its content in canonical order.
    #[must_use]
    pub fn canonical(mut self) -> Self {
        self.rules.sort_by_key(|rule| rule.id);
        self.cluster_lan.sort_unstable();
        self.cluster_lan.dedup();
        self.exposures.sort_unstable();
        self
    }

    /// The digest of the content. It leaves the revision out, so equal content has one digest whatever its number.
    ///
    /// What only a strict node uses counts only there. So a legacy snapshot has the digest that an agent without
    /// [`crate::FIREWALL_STRICT_CAPABILITY`] gives it: one that an operator pins, or that comes back when an update rolls
    /// back, forgets those members of the snapshot it finds stored, and must not seem to hold another one.
    ///
    /// For the same reason [`Self::peer_addresses`] never count. They are no part of the table, and the Hub numbers a
    /// change of them by itself.
    #[must_use]
    pub fn digest(&self) -> Digest {
        let Self {
            revision: _,
            rules,
            transport_ports,
            cluster_lan,
            access,
            lan_address,
            source_sets,
            exposures,
            peer_addresses: _,
        } = self.clone().canonical();
        let common = (rules, transport_ports, cluster_lan);
        let bytes = match access.unwrap_or_default() {
            Access::Legacy => serde_json::to_vec(&common),
            Access::Strict => serde_json::to_vec(&(common, lan_address, source_sets, exposures)),
        }
        .expect("a firewall snapshot serializes");
        Digest(Sha256::digest(bytes).into())
    }

    /// The digest of what only a strict node uses, whatever the node's access is. A legacy [`Self::digest`] leaves it out, so
    /// the Hub tells from here that it changed. None for a snapshot without those members.
    #[must_use]
    pub fn strict_digest(&self) -> Option<Digest> {
        let access = self.access?;
        let Self {
            lan_address,
            source_sets,
            exposures,
            ..
        } = self.clone().canonical();
        let bytes = serde_json::to_vec(&(access, lan_address, source_sets, exposures))
            .expect("a firewall snapshot serializes");
        Some(Digest(Sha256::digest(bytes).into()))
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

/// The SHA-256 of a snapshot's content or of the rules in `ufw`, lowercase hex on the wire.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Digest([u8; 32]);

impl Digest {
    /// The digest of `bytes`.
    #[must_use]
    pub fn of(bytes: &[u8]) -> Self {
        Self(Sha256::digest(bytes).into())
    }
}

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
    /// The id of this order when it switches the node's access. The node keeps under it what became of the switch
    /// ([`super::switch::Progress`]). The Hub names it only to an agent that announces
    /// [`crate::FIREWALL_ACCESS_CAPABILITY`]; any other refuses the member.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub switch: Option<String>,
}

/// The input of [`crate::action::FIREWALL_UFW_RETIRE`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Retire {
    /// The id of this order. The node keeps under it what became of the retirement ([`super::switch::Retirement`]), and
    /// answers the same order again from there.
    pub order: String,
    /// The snapshot the node enforces once `ufw` is off. Its revision is higher than any the node has seen, with the access
    /// the node has.
    pub snapshot: Snapshot,
    /// The operator allows in the snapshot that the node does not hold yet: they waited, since `ufw` decides about inbound
    /// access until then. An allow that is new and not named here is refused.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub allows: BTreeSet<u64>,
    /// The digest of the rules in `ufw` that somebody accepted to lose ([`super::ufw::Preflight::ufw_rules_sha256`]), also
    /// when there are none.
    pub ufw_rules_sha256: Digest,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::firewall::exposure::{self, Destination, Source, Zone};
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
    fn only_an_order_that_switches_the_access_names_itself() {
        let ports = TransportPorts::bootstrap(NonZeroU16::new(4253).unwrap());
        let apply = Apply {
            snapshot: Snapshot::new(1, Vec::new(), ports, Vec::new()),
            adds: None,
            switch: None,
        };
        // An agent from before the member refuses one it does not know.
        let encoded = serde_json::to_value(&apply).unwrap();
        assert_eq!(encoded.as_object().unwrap().len(), 1);
        assert_eq!(serde_json::from_value::<Apply>(encoded).unwrap(), apply);
        let switch = Apply {
            switch: Some("firewall-switch-1".into()),
            ..apply
        };
        let encoded = serde_json::to_value(&switch).unwrap();
        assert_eq!(encoded["switch"], "firewall-switch-1");
        assert_eq!(serde_json::from_value::<Apply>(encoded).unwrap(), switch);
    }

    #[test]
    fn an_order_to_retire_ufw_names_itself_and_what_was_accepted() {
        let retire = Retire {
            order: "ufw-retire-1".into(),
            snapshot: snapshot(),
            allows: BTreeSet::from([2]),
            ufw_rules_sha256: Digest::of(b""),
        };
        let encoded = serde_json::to_value(&retire).unwrap();
        assert_eq!(
            encoded["ufw_rules_sha256"],
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            "no rule at all"
        );
        assert_eq!(encoded["allows"], json!([2]));
        assert_eq!(
            serde_json::from_value::<Retire>(encoded.clone()).unwrap(),
            retire
        );
        for member in ["order", "snapshot", "ufw_rules_sha256"] {
            let mut short = encoded.clone();
            short.as_object_mut().unwrap().remove(member).unwrap();
            assert!(serde_json::from_value::<Retire>(short).is_err(), "{member}");
        }
        for (member, value) in [
            ("added_later", json!(true)),
            ("ufw_rules_sha256", json!("AB".repeat(32))),
        ] {
            let mut other = encoded.clone();
            other[member] = value;
            assert!(serde_json::from_value::<Retire>(other).is_err(), "{member}");
        }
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

    fn strict() -> Snapshot {
        Snapshot {
            access: Some(Access::Strict),
            lan_address: Some([192, 168, 6, 10].into()),
            source_sets: BTreeMap::from([(
                "admin".into(),
                BTreeSet::from([[10, 44, 0, 2].into(), "2001:db8::2".parse().unwrap()]),
            )]),
            exposures: vec![
                Exposure {
                    name: "web".into(),
                    zone: Zone::Wan,
                    source: Source::Any,
                    destination: Destination::Any,
                    port: NonZeroU16::new(443).unwrap(),
                    protocol: exposure::Protocol::Tcp,
                    path: exposure::Path::Host,
                },
                Exposure {
                    name: "database".into(),
                    zone: Zone::ClusterLan,
                    source: Source::Set("admin".into()),
                    destination: Destination::Address([192, 168, 6, 10].into()),
                    port: NonZeroU16::new(5432).unwrap(),
                    protocol: exposure::Protocol::Tcp,
                    path: exposure::Path::Docker,
                },
            ],
            ..snapshot()
        }
        .canonical()
    }

    #[test]
    fn a_strict_snapshot_round_trips_and_refuses_an_unknown_or_missing_member() {
        let sent = json!({"snapshot": strict()});
        assert_eq!(
            sent["snapshot"]["exposures"][0],
            json!({
                "name": "database", "zone": "cluster_lan", "source": {"set": "admin"},
                "destination": {"address": "192.168.6.10"}, "port": 5432, "protocol": "tcp", "path": "docker",
            })
        );
        assert_eq!(sent["snapshot"]["exposures"][1]["source"], "any");
        let read: Apply = serde_json::from_value(sent.clone()).unwrap();
        assert_eq!(read.snapshot, strict());
        let mut later = sent.clone();
        later["snapshot"]["exposures"][0]["added_later"] = json!("eth0");
        assert!(serde_json::from_value::<Apply>(later).is_err());
        // Without it the exposure would open more than was asked for.
        for member in ["zone", "source", "destination", "port", "protocol", "path"] {
            let mut short = sent.clone();
            let exposure = short["snapshot"]["exposures"][0].as_object_mut().unwrap();
            exposure.remove(member).unwrap();
            assert!(serde_json::from_value::<Apply>(short).is_err(), "{member}");
        }
    }

    /// An agent from before strict access drops the members it does not know from a stored snapshot.
    #[test]
    fn only_a_strict_digest_covers_what_only_a_strict_node_uses() {
        let mut legacy = strict();
        for access in [None, Some(Access::Legacy)] {
            legacy.access = access;
            assert_eq!(legacy.digest(), snapshot().digest());
        }
        assert_eq!(
            snapshot().digest().to_string(),
            "a25a5be89a728736e2942d897da0581e8ff6f4ecd597c81ee3d1488b57d9e815",
            "the digest of earlier releases"
        );
        let whole = strict().digest();
        assert_ne!(whole, snapshot().digest());
        let changes: [fn(&mut Snapshot); 4] = [
            |s| s.lan_address = None,
            |s| s.source_sets.clear(),
            |s| s.exposures.truncate(1),
            |s| s.rules.clear(),
        ];
        for change in changes {
            let mut other = strict();
            change(&mut other);
            assert_ne!(other.digest(), whole);
        }
        let mut reordered = strict();
        reordered.exposures.reverse();
        assert_eq!(reordered.digest(), whole);
    }

    /// An agent from before grants forgets the addresses of a stored snapshot, and must still name the same content.
    #[test]
    fn peer_addresses_are_optional_and_no_part_of_the_digest() {
        let mut named = snapshot();
        assert!(!json!(named).to_string().contains("peer_addresses"));
        named.peer_addresses = BTreeSet::from([[10, 44, 0, 3].into(), [192, 168, 6, 10].into()]);
        assert_eq!(
            json!(named)["peer_addresses"],
            json!(["10.44.0.3", "192.168.6.10"])
        );
        let sent: Snapshot = serde_json::from_value(json!(named)).unwrap();
        assert_eq!(sent, named);
        assert_eq!(sent.digest(), snapshot().digest());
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
