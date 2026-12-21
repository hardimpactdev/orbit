//! The tunnel's live health as the kernel reports it: whether the interface is up, and each peer's latest handshake
//! and traffic. A hub reports every Node's peer, a peer node every hub peer it holds. Reading changes nothing, and it
//! is separate from the converge evidence of [`super::peer::observe`]: a stale handshake never marks a node out of
//! sync.

use std::collections::BTreeMap;
use std::time::Duration;

use orbit_proto::state::WireGuardPeerPath;

use super::host::Host;
use super::kernel::{DeviceState, IpNet};
use super::peer;

/// One peer's handshake, traffic, and (for Cluster LAN peers) active transport path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerTraffic {
    /// Base64 public key.
    pub public_key: String,
    /// Since the Unix epoch; `None` before the first handshake (or when a LAN peer was removed to
    /// use the hub path).
    pub last_handshake: Option<Duration>,
    pub rx_bytes: Option<u64>,
    pub tx_bytes: Option<u64>,
    /// Active path for a configured Cluster LAN peer (`lan` when `/32` is installed on the device,
    /// `hub` otherwise); `None` for non-LAN peers such as the hub peer or peers on the VPN hub.
    pub path: Option<WireGuardPeerPath>,
}

/// The interface's state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tunnel {
    /// The device is up, with its listen port and its peers sorted by public key.
    Up {
        listen_port: u16,
        peers: Vec<PeerTraffic>,
    },
    /// The link exists but is administratively down.
    Down,
    /// No WireGuard device has the name.
    Missing,
}

/// The device's peers sorted by public key, with no key material besides their public keys.
pub(super) fn traffic(device: &DeviceState) -> Vec<PeerTraffic> {
    let mut peers: Vec<PeerTraffic> = device
        .peers
        .iter()
        .map(|peer| PeerTraffic {
            public_key: super::keys::encode(&peer.public_key),
            last_handshake: peer.last_handshake,
            rx_bytes: Some(peer.rx_bytes),
            tx_bytes: Some(peer.tx_bytes),
            path: None,
        })
        .collect();
    peers.sort_by(|a, b| a.public_key.cmp(&b.public_key));
    peers
}

/// Combines kernel peer traffic with the saved Cluster LAN peer list so every configured LAN peer
/// is reported with `path: "lan" | "hub"` even when removed from the kernel device to route via the
/// hub.
fn traffic_with_lan_paths(host: &Host, device: &DeviceState) -> Vec<PeerTraffic> {
    let lan_peers: BTreeMap<String, IpNet> = peer::read_saved(host)
        .filter(|(_, input)| {
            super::keys::decode_public(&input.hub.public_key)
                .is_some_and(|hub| device.peer(&hub).is_some())
        })
        .map(|(_, input)| {
            input
                .lan_peers
                .into_iter()
                .map(|lan| (lan.public_key, IpNet::from(lan.allowed_ips)))
                .collect()
        })
        .unwrap_or_default();

    let mut peers: Vec<PeerTraffic> = device
        .peers
        .iter()
        .map(|peer| {
            let public_key = super::keys::encode(&peer.public_key);
            let path = lan_peers.get(&public_key).map(|expected| {
                if peer.allowed_ips.contains(expected) {
                    WireGuardPeerPath::Lan
                } else {
                    WireGuardPeerPath::Hub
                }
            });
            PeerTraffic {
                public_key,
                last_handshake: peer.last_handshake,
                rx_bytes: Some(peer.rx_bytes),
                tx_bytes: Some(peer.tx_bytes),
                path,
            }
        })
        .collect();

    for lan_key in lan_peers.keys() {
        if !peers.iter().any(|peer| &peer.public_key == lan_key) {
            peers.push(PeerTraffic {
                public_key: lan_key.clone(),
                last_handshake: None,
                rx_bytes: None,
                tx_bytes: None,
                path: Some(WireGuardPeerPath::Hub),
            });
        }
    }
    peers.sort_by(|a, b| a.public_key.cmp(&b.public_key));
    peers
}

/// Reads the interface from the kernel. An error means the kernel could not be read: the state is unknown.
pub fn tunnel(host: &Host) -> std::io::Result<Tunnel> {
    let Some(link) = host.kernel.link(&host.interface)? else {
        return Ok(Tunnel::Missing);
    };
    if link.kind.as_deref() != Some("wireguard") {
        return Ok(Tunnel::Missing);
    }
    if !link.up {
        return Ok(Tunnel::Down);
    }
    Ok(match host.kernel.device(&host.interface)? {
        Some(device) => Tunnel::Up {
            listen_port: device.listen_port,
            peers: traffic_with_lan_paths(host, &device),
        },
        None => Tunnel::Missing,
    })
}

#[cfg(test)]
mod tests {
    use super::super::fixture::Fixture;
    use super::super::hub;
    use super::*;
    use std::num::NonZeroU16;

    fn key(c: char) -> String {
        format!("{}A=", c.to_string().repeat(42))
    }

    fn make_hub(f: &Fixture) {
        let input = hub::Input {
            address: "10.6.0.1/24".parse().unwrap(),
            listen_port: NonZeroU16::new(51820).unwrap(),
            peers: vec![
                hub::Peer {
                    name: "beast".into(),
                    public_key: key('E'),
                    address: "10.6.0.5".parse().unwrap(),
                },
                hub::Peer {
                    name: "sabre".into(),
                    public_key: key('F'),
                    address: "10.6.0.6".parse().unwrap(),
                },
            ],
        };
        hub::converge(&f.host, &input, || Ok(())).unwrap();
    }

    #[test]
    fn tunnel_reports_every_peer_with_injected_traffic_and_changes_nothing() {
        let f = Fixture::new("orbit");
        make_hub(&f);
        f.kernel.set_traffic(
            "orbit",
            &key('F'),
            Some(Duration::from_secs(1_800_000_000)),
            7,
            9,
        );
        let before = f.live_peers();
        f.kernel.clear_log();
        let Tunnel::Up { listen_port, peers } = tunnel(&f.host).unwrap() else {
            panic!("the hub is up");
        };
        assert_eq!(listen_port, 51820);
        assert_eq!(
            peers,
            vec![
                PeerTraffic {
                    public_key: key('E'),
                    last_handshake: None,
                    rx_bytes: Some(0),
                    tx_bytes: Some(0),
                    path: None,
                },
                PeerTraffic {
                    public_key: key('F'),
                    last_handshake: Some(Duration::from_secs(1_800_000_000)),
                    rx_bytes: Some(7),
                    tx_bytes: Some(9),
                    path: None,
                },
            ]
        );
        assert_eq!(f.live_peers(), before);
        assert!(f.kernel.log().is_empty(), "{:?}", f.kernel.log());
    }

    #[test]
    fn tunnel_tells_a_down_or_missing_interface_from_an_unreadable_kernel() {
        let f = Fixture::new("orbit");
        assert_eq!(tunnel(&f.host).unwrap(), Tunnel::Missing);
        f.kernel.add_link("orbit", Some("veth"), &[]);
        assert_eq!(tunnel(&f.host).unwrap(), Tunnel::Missing);

        let f = Fixture::new("orbit");
        make_hub(&f);
        f.kernel.set_down("orbit");
        assert_eq!(tunnel(&f.host).unwrap(), Tunnel::Down);

        f.kernel.fail("link");
        assert!(tunnel(&f.host).is_err());
    }
}
