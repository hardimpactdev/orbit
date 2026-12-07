//! The private DNS zone the hub answers. A port of Orbit's listener catalog (`PrivateDnsAnswerCatalog`,
//! `CatalogPrivateDnsAnswerSelector`, `WireGuardDnsRequesterResolver`, `ClusterRouterDnsSelection` overrides; the
//! shape `DnsmasqPrivateDnsManager` writes to `catalog.json`), with the answer rules of `docs/reference/private-dns.md`.
//!
//! - `records`: exact names (Route domains, `gateway.orbit` and the other platform names).
//! - `suffixes`: Cluster and Node TLDs; a suffix answers itself and every name below it.
//! - `requesters`: WireGuard source address → node; `overrides`: per node, a name or suffix with another address. This
//!   is the split horizon that gives a Cluster's members its Router's LAN address.
//!
//! Lookup order, as Orbit's: the requester's override for the exact name, the exact record, then the suffix (the
//! requester's override for that suffix first). Changes from Orbit, both from ADR 0248: the most specific suffix wins
//! (dnsmasq's rule) where Orbit took the first in file order, and a non-A question on a zone name answers NODATA where
//! Orbit forwarded it (and answered unknown types as A).

use std::{
    collections::BTreeMap,
    net::{IpAddr, Ipv4Addr},
};

use serde::{Deserialize, Serialize};

use super::net::valid_domain;

/// TTL of every answer (`PrivateDnsAnswerExpiry`).
pub const TTL: u32 = 30;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Zone {
    #[serde(default)]
    pub records: BTreeMap<String, Ipv4Addr>,
    #[serde(default)]
    pub suffixes: BTreeMap<String, Ipv4Addr>,
    #[serde(default)]
    pub requesters: BTreeMap<IpAddr, String>,
    #[serde(default)]
    pub overrides: BTreeMap<String, BTreeMap<String, Ipv4Addr>>,
}

/// What a question gets.
#[derive(Debug, Clone, PartialEq)]
pub enum Answer {
    /// One A record, authoritative.
    Address(Ipv4Addr),
    /// The name is in the zone but has no record of the asked type: NOERROR, no answer.
    NoData,
    /// Not a zone name: the hub's upstream resolvers answer it.
    Forward,
}

/// At most this many entries per map, so a zone stays a small file.
const MAX_ENTRIES: usize = 100_000;

impl Zone {
    pub fn validate(&self) -> Result<(), String> {
        let invalid = |what: String| Err(format!("vpn.dns_zone_invalid: {what}"));
        for map in [&self.records, &self.suffixes] {
            if map.len() > MAX_ENTRIES {
                return invalid("too many entries".into());
            }
            if let Some(name) = map.keys().find(|n| !valid_domain(n)) {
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
            if let Some(name) = names.keys().find(|n| !valid_domain(n)) {
                return invalid(format!("override name {name:?}"));
            }
        }
        Ok(())
    }

    /// Answers a question for `name` (any case, with or without the final dot) from `source`.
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
                let suffix = self.suffix_of(&name)?;
                overrides
                    .and_then(|o| o.get(suffix))
                    .or_else(|| self.suffixes.get(suffix))
                    .copied()
            });
        match found {
            Some(address) if is_a => Answer::Address(address),
            Some(_) => Answer::NoData,
            None => Answer::Forward,
        }
    }

    /// The most specific suffix that is `name` or one of its parents.
    fn suffix_of(&self, name: &str) -> Option<&str> {
        let mut candidate = name;
        loop {
            if let Some((key, _)) = self.suffixes.get_key_value(candidate) {
                return Some(key);
            }
            candidate = candidate.split_once('.')?.1;
        }
    }
}

/// Lowercase, without the final dot (`DnsQuestion`).
pub fn normalize(name: &str) -> String {
    name.trim_end_matches('.').to_ascii_lowercase()
}

/// An IPv4 address seen as `::ffff:a.b.c.d` on a dual-stack socket is the IPv4 address (`inet_pton` normalization).
fn canonical(source: IpAddr) -> IpAddr {
    match source {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        v4 => v4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zone() -> Zone {
        serde_json::from_value(serde_json::json!({
            "records": {"gateway.orbit": "10.6.0.2", "shop.example.com": "10.6.0.9", "app.test": "10.6.0.9"},
            "suffixes": {"test": "10.6.0.7", "beast": "10.6.0.5", "dev.test": "10.6.0.8"},
            "requesters": {"10.6.0.5": "beast", "10.6.0.6": "sabre", "10.6.0.10": "laptop"},
            "overrides": {
                "beast": {"test": "192.168.6.20", "app.test": "192.168.6.20"},
                "sabre": {"test": "192.168.6.20"}
            }
        }))
        .unwrap()
    }

    fn a(z: &Zone, name: &str, from: &str) -> Answer {
        z.answer(name, true, from.parse().unwrap())
    }

    #[test]
    fn exact_records_answer_any_case_with_the_final_dot() {
        let z = zone();
        assert_eq!(
            a(&z, "Gateway.Orbit.", "10.6.0.10"),
            Answer::Address("10.6.0.2".parse().unwrap())
        );
    }

    #[test]
    fn a_suffix_answers_itself_and_every_descendant() {
        let z = zone();
        let wg = Answer::Address("10.6.0.7".parse().unwrap());
        assert_eq!(a(&z, "test", "10.6.0.10"), wg);
        assert_eq!(a(&z, "x.y.test", "10.6.0.10"), wg);
        assert_eq!(a(&z, "attest", "10.6.0.10"), Answer::Forward);
    }

    #[test]
    fn the_most_specific_suffix_wins() {
        let z = zone();
        assert_eq!(
            a(&z, "a.dev.test", "10.6.0.10"),
            Answer::Address("10.6.0.8".parse().unwrap())
        );
    }

    #[test]
    fn cluster_members_get_the_router_lan_address_and_others_its_wireguard_address() {
        // The split horizon of `ClusterRouterDnsSelection`: overrides by requester node, for the TLD and its Routes.
        let z = zone();
        let lan = Answer::Address("192.168.6.20".parse().unwrap());
        assert_eq!(a(&z, "shop.test", "10.6.0.5"), lan);
        assert_eq!(a(&z, "shop.test", "10.6.0.6"), lan);
        assert_eq!(a(&z, "app.test", "10.6.0.5"), lan);
        assert_eq!(
            a(&z, "app.test", "10.6.0.6"),
            Answer::Address("10.6.0.9".parse().unwrap()),
            "an exact record beats a suffix override"
        );
        assert_eq!(
            a(&z, "shop.test", "10.6.0.10"),
            Answer::Address("10.6.0.7".parse().unwrap())
        );
        assert_eq!(
            a(&z, "shop.test", "::ffff:10.6.0.5"),
            lan,
            "a mapped IPv4 source is the same requester"
        );
        assert_eq!(
            a(&z, "shop.test", "10.9.9.9"),
            Answer::Address("10.6.0.7".parse().unwrap()),
            "an unknown requester gets the plain answer"
        );
    }

    #[test]
    fn other_types_on_zone_names_are_nodata_and_other_names_forward() {
        let z = zone();
        let from = "10.6.0.10".parse().unwrap();
        assert_eq!(z.answer("shop.example.com", false, from), Answer::NoData);
        assert_eq!(z.answer("x.test", false, from), Answer::NoData);
        assert_eq!(z.answer("example.com", true, from), Answer::Forward);
        assert_eq!(
            z.answer("sub.shop.example.com", true, from),
            Answer::Forward,
            "an exact record covers no descendant"
        );
    }

    #[test]
    fn validation_refuses_bad_names_and_orphan_overrides() {
        let mut z = zone();
        assert!(z.validate().is_ok());
        z.records.insert("Bad Name".into(), Ipv4Addr::LOCALHOST);
        assert!(z.validate().is_err());
        let mut z = zone();
        z.overrides.insert("ghost".into(), BTreeMap::new());
        assert!(z.validate().unwrap_err().contains("ghost"));
    }
}
