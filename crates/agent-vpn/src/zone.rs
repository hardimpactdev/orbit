//! The private DNS zone the hub answers: [`Zone`] and its lookup are `orbit-vpn-zone`'s, the one shape the Gateway
//! builds (`orbit-gateway-core`'s `vpn_zone`), this agent validates, saves and verifies (see [`super::dns`]), and
//! `orbit-dns.service` serves. The lookup order and the changes from Orbit are documented with the type.

pub use orbit_vpn_zone::{Answer, Zone};

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, net::Ipv4Addr};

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
