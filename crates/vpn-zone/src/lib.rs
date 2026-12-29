//! The private DNS zone the Hub builds (`orbit-hub-core`'s `vpn_zone`) and the hub's agent answers from
//! (`orbit-agent-vpn`'s `dns`). A port of Orbit's listener catalog (`PrivateDnsAnswerCatalog`,
//! `CatalogPrivateDnsAnswerSelector`, `WireGuardDnsRequesterResolver`, `ClusterRouterDnsSelection` overrides; the
//! shape `DnsmasqPrivateDnsManager` writes to `catalog.json`), with the answer rules of `docs/reference/private-dns.md`.
//!
//! - `records`: exact names (Route domains, `hub.orbit`, its former name and the other platform names).
//! - `suffixes`: Cluster and Node TLDs; a suffix answers itself and every name below it.
//! - `requesters`: `WireGuard` source address → node; `overrides`: per node, a name or suffix with another address. This
//!   is the split horizon that gives a Cluster's members its Router's LAN address.
//!
//! Lookup order, as Orbit's: the requester's override for the exact name, the exact record, then the suffix (the
//! requester's override for that suffix first). Changes from Orbit, both from ADR 0248: the most specific suffix wins
//! (dnsmasq's rule) where Orbit took the first in file order, and a non-A question on a zone name answers NODATA where
//! Orbit forwarded it (and answered unknown types as A).
//!
//! The serialized form is the `dns` part of `vpn.converge` and the `zone` of the agent's `vpn/dns.json`: compact JSON
//! with the fields in this order, every map ordered by key. The agent digests those bytes, so the field order, the map
//! types and the derived serialization are part of the wire format. [`Published`] is that file's whole envelope, which
//! the agent and the standalone `orbit-dns` server both read, and the params of `dns.converge`.

use std::{
    collections::BTreeMap,
    net::{IpAddr, Ipv4Addr},
};

use serde::{Deserialize, Serialize};

/// At most this many entries per map, so a zone stays a small file.
pub const MAX_ENTRIES: usize = 100_000;

/// TTL in seconds of every answer from the zone (`PrivateDnsAnswerExpiry`). `orbit-proto`'s `cluster::DNS_TTL` is the
/// same value; `orbit-agent-vpn`'s tests pin the two together.
pub const DNS_TTL: u32 = 30;

/// The listen addresses and zone a converge last applied: the agent's `vpn/dns.json`, the file `orbit-dns` serves, and
/// the params of `dns.converge`.
///
/// `lan` is optional and left out when absent, so an envelope without it has the bytes (and the digest) it had before
/// the field existed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Published {
    /// The `WireGuard` address the server answers on.
    pub listen: IpAddr,
    /// A LAN address the server also answers on, for nodes whose resolver is the `dns` holder's `lan_ip`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lan: Option<IpAddr>,
    /// The zone it answers from.
    pub zone: Zone,
}

impl Published {
    /// Every address the server answers on: `listen`, then `lan` when it is another address.
    #[must_use]
    pub fn listeners(&self) -> Vec<IpAddr> {
        let mut out = vec![self.listen];
        out.extend(self.lan.filter(|lan| *lan != self.listen));
        out
    }

    /// The canonical bytes: compact JSON in field order, the form the agent saves and digests.
    ///
    /// # Panics
    ///
    /// Never: the envelope is plain data with string keys.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("a published zone serializes")
    }

    /// SHA-256 of [`Published::to_bytes`] as lowercase hex: the digest the agent answers and the Hub expects.
    #[must_use]
    pub fn digest(&self) -> String {
        use sha2::Digest as _;
        use std::fmt::Write as _;
        sha2::Sha256::digest(self.to_bytes()).iter().fold(
            String::with_capacity(64),
            |mut hex, b| {
                let _ = write!(hex, "{b:02x}");
                hex
            },
        )
    }
}

/// The private DNS zone: exact records, suffixes, and per-requester overrides.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Zone {
    /// Exact names and their address. [`WITHHELD`] keeps a name in the zone without an address, over any suffix.
    #[serde(default)]
    pub records: BTreeMap<String, Ipv4Addr>,
    /// Suffixes and their address: each answers itself and every name below it. [`WITHHELD`] keeps all of them without one.
    #[serde(default)]
    pub suffixes: BTreeMap<String, Ipv4Addr>,
    /// `WireGuard` source address → the node that asks from it.
    #[serde(default)]
    pub requesters: BTreeMap<IpAddr, String>,
    /// Per requester node, names or suffixes that answer another address for it.
    #[serde(default)]
    pub overrides: BTreeMap<String, BTreeMap<String, Ipv4Addr>>,
}

/// The address of a record or suffix whose names must not resolve, not even through a suffix that covers it: the question gets
/// [`Answer::NoData`]. It has the wire form of any record, so a server that does not know it answers an address that
/// names no host, and still never the suffix's.
pub const WITHHELD: Ipv4Addr = Ipv4Addr::UNSPECIFIED;

/// What a question gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "a DNS question has exactly these three outcomes; the agent's server matches every one"
)]
pub enum Answer {
    /// One A record, authoritative.
    Address(Ipv4Addr),
    /// The name is in the zone but has no record of the asked type, or is [`WITHHELD`]: NOERROR, no answer.
    NoData,
    /// Not a zone name: the hub's upstream resolvers answer it.
    Forward,
}

impl Zone {
    /// Checks the zone the agent accepts: valid names (see [`valid_name`]), at most [`MAX_ENTRIES`] per map, and
    /// overrides only for a known requester node.
    ///
    /// # Errors
    ///
    /// `vpn.dns_zone_invalid: <what>` naming the first problem found.
    pub fn validate(&self) -> Result<(), String> {
        let invalid = |what: String| Err(format!("vpn.dns_zone_invalid: {what}"));
        for map in [&self.records, &self.suffixes] {
            if map.len() > MAX_ENTRIES {
                return invalid("too many entries".into());
            }
            if let Some(name) = map.keys().find(|n| !valid_name(n)) {
                return invalid(format!("name {name:?}"));
            }
        }
        if self.requesters.len() > MAX_ENTRIES {
            return invalid("too many requesters".into());
        }
        for (node, names) in &self.overrides {
            if !self.requesters.values().any(|n| n == node) {
                return invalid(format!("override for {node:?}, which is no requester"));
            }
            if let Some(name) = names.keys().find(|n| !valid_name(n)) {
                return invalid(format!("override name {name:?}"));
            }
        }
        Ok(())
    }

    /// Answers a question for `name` (any case, with or without the final dot) from `source`. `is_a` says whether
    /// the question asks for an A record.
    #[must_use]
    #[expect(
        clippy::fn_params_excessive_bools,
        reason = "the signature the agent's DNS server and its tests call; a question is A or any other type"
    )]
    pub fn answer(&self, name: &str, is_a: bool, source: IpAddr) -> Answer {
        let name = normalize(name);
        let overrides = self
            .requesters
            .get(&canonical(source))
            .and_then(|node| self.overrides.get(node));
        let found = overrides
            .and_then(|o| o.get(&name))
            .or_else(|| self.records.get(&name))
            .copied()
            .or_else(|| {
                let suffix = suffix_of(&self.suffixes, &name)?;
                overrides
                    .and_then(|o| o.get(suffix))
                    .or_else(|| self.suffixes.get(suffix))
                    .copied()
            });
        match found {
            Some(address) if is_a && address != WITHHELD => Answer::Address(address),
            Some(_) => Answer::NoData,
            None => Answer::Forward,
        }
    }
}

/// The most specific key of `suffixes` that is `name` or one of its parents.
#[must_use]
pub fn suffix_of<'a, V>(suffixes: &'a BTreeMap<String, V>, name: &str) -> Option<&'a str> {
    let mut candidate = name;
    loop {
        if let Some((key, _)) = suffixes.get_key_value(candidate) {
            return Some(key);
        }
        candidate = candidate.split_once('.')?.1;
    }
}

/// Lowercase, without the final dot (`DnsQuestion`).
#[must_use]
pub fn normalize(name: &str) -> String {
    name.trim_end_matches('.').to_ascii_lowercase()
}

/// A DNS name Orbit routes or answers: lowercase labels of `[a-z0-9-]`, 1 to 63 bytes each, at most 253 in all, with
/// no leading or trailing dot or hyphen. Orbit's `PeerDnsPolicy` and `DnsQuestion` normalize to this form.
#[must_use]
pub fn valid_name(name: &str) -> bool {
    (1..=253).contains(&name.len())
        && name.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

/// [`valid_name`] under the name the agent's routing checks use.
pub use valid_name as valid_domain;

/// An IPv4 address seen as `::ffff:a.b.c.d` on a dual-stack socket is the IPv4 address (`inet_pton` normalization).
fn canonical(source: IpAddr) -> IpAddr {
    match source {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        v4 @ IpAddr::V4(_) => v4,
    }
}

#[cfg(test)]
mod tests;
