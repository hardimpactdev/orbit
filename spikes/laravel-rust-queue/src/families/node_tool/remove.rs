//! Preflight for the approved offline removal's live Hub peer mutation.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::Ipv4Addr,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use orbit_executor_core::action::Action;
use orbit_nats::{crypto::OrderSigner, machine::OrderPayload};
use serde::Deserialize;
use serde_json::json;

type PeerSet = BTreeMap<String, BTreeSet<String>>;

#[derive(Deserialize)]
struct HubLink {
    public_key: Option<String>,
    up: bool,
    listen_port: u16,
    fwmark: u32,
}

#[derive(Debug, PartialEq, Eq)]
enum Refusal {
    HubNotReady,
    PeerSetChanged,
    InvalidPeer,
    InvalidOrder,
    OversizeOrder,
}

/// Qualify the exact admitted /32 peer set against independent Hub observations.
/// The returned payload retains the worker's bound addressing and nonce.
fn peer_update(
    mut order: OrderPayload,
    hub_key: &str,
    key_file_public_key: Option<&str>,
    link: &HubLink,
    expected_port: u16,
    departing_key: &str,
    admitted: &PeerSet,
    live: &PeerSet,
) -> Result<OrderPayload, Refusal> {
    if !link.up
        || expected_port == 0
        || link.listen_port != expected_port
        || link.fwmark != u32::from(expected_port)
        || link.public_key.as_deref() != Some(hub_key)
        || key_file_public_key != Some(hub_key)
        || !valid_key(hub_key)
    {
        return Err(Refusal::HubNotReady);
    }
    if live != admitted || !admitted.contains_key(departing_key) {
        return Err(Refusal::PeerSetChanged);
    }
    if order.action != Action::WireguardPeersEnsure.name()
        || order.target.as_str() != order.node.as_str()
    {
        return Err(Refusal::InvalidOrder);
    }
    let mut addresses = BTreeSet::new();
    for (peer, prefixes) in admitted {
        let Some(address) = prefixes
            .first()
            .and_then(|prefix| prefix.strip_suffix("/32")?.parse::<Ipv4Addr>().ok())
        else {
            return Err(Refusal::InvalidPeer);
        };
        if peer == hub_key || !valid_key(peer) || prefixes.len() != 1 || !addresses.insert(address)
        {
            return Err(Refusal::InvalidPeer);
        }
    }

    let peers: Vec<_> = admitted
        .iter()
        .filter(|(peer, _)| peer.as_str() != departing_key)
        .map(|(key, prefixes)| json!({"public_key": key, "allowed_ips": prefixes}))
        .collect();
    if peers.len() > 128 {
        return Err(Refusal::OversizeOrder);
    }
    order.input = json!({"interface": "orbit", "public_key": hub_key, "peers": peers});

    // Signing here only checks the wire envelope. The bound worker signs with its
    // real key at dispatch, with the same payload format.
    OrderSigner::from_seed(&[0; 32])
        .sign(&order)
        .map_err(|error| match error {
            orbit_nats::crypto::SignError::TooLarge => Refusal::OversizeOrder,
            _ => Refusal::InvalidOrder,
        })?;
    Ok(order)
}

fn valid_key(key: &str) -> bool {
    key.len() == 44
        && STANDARD
            .decode(key)
            .is_ok_and(|bytes| bytes.len() == 32 && bytes.iter().any(|&byte| byte != 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(byte: u8) -> String {
        STANDARD.encode([byte; 32])
    }

    fn qualify(
        count: u8,
        omit_neighbor: bool,
        link_up: bool,
        port: u16,
        mark: u32,
    ) -> Result<OrderPayload, Refusal> {
        let hub = key(200);
        let admitted: PeerSet = (1..=count)
            .map(|id| (key(id), BTreeSet::from([format!("10.10.0.{id}/32")])))
            .collect();
        let mut live = admitted.clone();
        if omit_neighbor {
            live.remove(&key(2));
        }
        let order = serde_json::from_value(json!({
            "action": "wireguard.peers.ensure",
            "node": "18",
            "target": "18",
            "operation": "901:ensure-hub-peers",
            "nonce": "000102030405060708090a0b0c0d0e0f",
            "expires_ms": 1796230630000_u64,
        }))
        .unwrap();
        peer_update(
            order,
            &hub,
            Some(&hub),
            &HubLink {
                public_key: Some(hub.clone()),
                up: link_up,
                listen_port: port,
                fwmark: mark,
            },
            51820,
            &key(1),
            &admitted,
            &live,
        )
    }

    #[test]
    fn exact_live_peer_set_is_required_and_only_the_departing_peer_is_removed() {
        let order = qualify(2, false, true, 51820, 51820).unwrap();
        assert_eq!(
            order.input["peers"],
            json!([{
                "public_key": key(2), "allowed_ips": ["10.10.0.2/32"],
            }])
        );
        assert_eq!(
            qualify(2, true, true, 51820, 51820).unwrap_err(),
            Refusal::PeerSetChanged
        );
        assert_eq!(
            qualify(2, false, false, 51820, 51820).unwrap_err(),
            Refusal::HubNotReady
        );
    }

    #[test]
    fn hub_interface_settings_must_match_the_frozen_port() {
        for (port, mark) in [(51821, 51820), (51820, 0), (51820, 51821)] {
            assert_eq!(
                qualify(2, false, true, port, mark).unwrap_err(),
                Refusal::HubNotReady
            );
        }
    }

    #[test]
    fn a_set_below_the_primitive_peer_limit_can_exceed_the_signed_wire_limit() {
        let last_that_fits = (2..=128)
            .take_while(|count| qualify(*count, false, true, 51820, 51820).is_ok())
            .last()
            .unwrap();
        assert!(last_that_fits < 128);
        assert_eq!(
            qualify(last_that_fits + 1, false, true, 51820, 51820).unwrap_err(),
            Refusal::OversizeOrder
        );
    }
}
