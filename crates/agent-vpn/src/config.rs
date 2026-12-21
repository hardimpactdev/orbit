//! The stored interface file `/etc/wireguard/<interface>.conf`, in the `wg-quick` format without its hooks: the
//! interface's addresses and listen port and each peer. It holds no key (the private key is in `<interface>.key`) and
//! no shell command. The boot unit reads it back with [`parse`].

use super::kernel::{IpNet, Key};
use super::keys;

/// One stored peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredPeer {
    pub public_key: Key,
    /// `host:port`, resolved when the file is applied.
    pub endpoint: Option<String>,
    pub allowed_ips: Vec<IpNet>,
    pub keepalive: u16,
}

/// What the file says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stored {
    pub addresses: Vec<IpNet>,
    pub listen_port: Option<u16>,
    pub peers: Vec<StoredPeer>,
}

impl Stored {
    /// Whether this file describes a hub interface rather than a peer interface.
    ///
    /// Both a hub and a Cluster-member peer carry `ListenPort`; a peer file always carries its hub peer with an
    /// `Endpoint`, whereas a hub file has only inbound peers (no `Endpoint`).
    pub fn is_hub(&self) -> bool {
        self.listen_port.is_some() && self.peers.iter().all(|peer| peer.endpoint.is_none())
    }
}

/// Keys older agents wrote, which the boot unit ignores: the hooks ran `wg` and `resolvectl`, which the agent now does
/// itself from the key file and the DNS marker.
const LEGACY: &[&str] = &[
    "postup",
    "predown",
    "postdown",
    "preup",
    "privatekey",
    "saveconfig",
    "dns",
    "table",
    "mtu",
];

/// Reads a stored file.
pub fn parse(text: &str) -> Result<Stored, String> {
    let mut stored = Stored::default();
    let mut section = None::<&str>;
    let mut peer: Option<(Option<Key>, StoredPeer)> = None;
    let finish = |peer: Option<(Option<Key>, StoredPeer)>, stored: &mut Stored| {
        if let Some((key, mut entry)) = peer {
            let key = key.ok_or("a [Peer] has no PublicKey")?;
            entry.public_key = key;
            stored.peers.push(entry);
        }
        Ok::<_, String>(())
    };
    for (number, raw) in text.lines().enumerate() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let at = |what: String| format!("line {}: {what}", number + 1);
        if line.starts_with('[') {
            finish(peer.take(), &mut stored).map_err(at)?;
            section = match line.to_ascii_lowercase().as_str() {
                "[interface]" => Some("interface"),
                "[peer]" => {
                    peer = Some((
                        None,
                        StoredPeer {
                            public_key: [0; 32],
                            endpoint: None,
                            allowed_ips: Vec::new(),
                            keepalive: 0,
                        },
                    ));
                    Some("peer")
                }
                other => return Err(at(format!("unknown section {other}"))),
            };
            continue;
        }
        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| at("expected Key = Value".into()))?;
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim();
        let list = || -> Result<Vec<IpNet>, String> {
            value
                .split(',')
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::parse)
                .collect()
        };
        match (section, key.as_str(), peer.as_mut()) {
            (Some("interface"), "address", _) => stored.addresses.extend(list().map_err(at)?),
            (Some("interface"), "listenport", _) => {
                stored.listen_port = Some(
                    value
                        .parse()
                        .map_err(|_| at(format!("ListenPort {value:?}")))?,
                );
            }
            (Some("interface" | "peer"), key, _) if LEGACY.contains(&key) => {
                tracing::debug!(key, "ignoring a legacy wg-quick setting");
            }
            (Some("peer"), "publickey", Some((slot, _))) => {
                *slot = Some(keys::decode_public(value).ok_or_else(|| at("PublicKey".into()))?);
            }
            (Some("peer"), "endpoint", Some((_, entry))) => entry.endpoint = Some(value.into()),
            (Some("peer"), "allowedips", Some((_, entry))) => {
                entry.allowed_ips.extend(list().map_err(at)?);
            }
            (Some("peer"), "persistentkeepalive", Some((_, entry))) => {
                entry.keepalive = if value == "off" {
                    0
                } else {
                    value
                        .parse()
                        .map_err(|_| at(format!("PersistentKeepalive {value:?}")))?
                };
            }
            (Some("peer"), "presharedkey", _) => {
                return Err(at("PresharedKey is not supported".into()));
            }
            (_, key, _) => return Err(at(format!("unknown setting {key}"))),
        }
    }
    finish(peer.take(), &mut stored)?;
    Ok(stored)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HUB: &str = "HHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHE=";

    #[test]
    fn reads_a_peer_file_and_ignores_legacy_hooks() {
        let text = format!(
            "# Managed by Orbit.\n[Interface]\nAddress = 10.6.0.5/24, fd00:6::5/64\nPostUp = wg set %i private-key /etc/wireguard/orbit.key\n\n\
             [Peer]\nPublicKey = {HUB}\nEndpoint = vpn.example.net:51820\nAllowedIPs = 10.6.0.0/24\nPersistentKeepalive = 25\n"
        );
        let stored = parse(&text).unwrap();
        assert_eq!(
            stored.addresses,
            vec![
                "10.6.0.5/24".parse().unwrap(),
                "fd00:6::5/64".parse().unwrap()
            ]
        );
        assert_eq!(stored.listen_port, None);
        assert_eq!(stored.peers.len(), 1);
        let peer = &stored.peers[0];
        assert_eq!(keys::encode(&peer.public_key), HUB);
        assert_eq!(peer.endpoint.as_deref(), Some("vpn.example.net:51820"));
        assert_eq!(peer.allowed_ips, vec!["10.6.0.0/24".parse().unwrap()]);
        assert_eq!(peer.keepalive, 25);
    }

    #[test]
    fn reads_a_hub_file_with_peer_comments() {
        let text = format!(
            "[Interface]\nAddress = 10.6.0.1/24\nListenPort = 51820\n\n[Peer]\n# beast\nPublicKey = {HUB}\nAllowedIPs = 10.6.0.5/32\n"
        );
        let stored = parse(&text).unwrap();
        assert_eq!(stored.listen_port, Some(51820));
        assert_eq!(stored.peers[0].endpoint, None);
        assert!(stored.is_hub());
    }

    #[test]
    fn peer_file_with_listen_port_is_not_a_hub() {
        let text = format!(
            "[Interface]\nAddress = 10.6.0.5/24\nListenPort = 51820\n\n[Peer]\nPublicKey = {HUB}\nEndpoint = vpn.example.net:51820\nAllowedIPs = 10.6.0.0/24\nPersistentKeepalive = 25\n"
        );
        let stored = parse(&text).unwrap();
        assert_eq!(stored.listen_port, Some(51820));
        assert!(!stored.is_hub());

        let empty_hub = parse("[Interface]\nAddress = 10.6.0.1/24\nListenPort = 51820\n").unwrap();
        assert!(empty_hub.is_hub());
    }

    #[test]
    fn refuses_what_it_cannot_apply() {
        for bad in [
            "[Interface]\nAddress = 10.6.0.1\n",
            "[Interface]\nListenPort = big\n",
            "[Peer]\nAllowedIPs = 10.6.0.0/24\n",
            "[Peer]\nPublicKey = short\n",
            "[Interface]\nBogus = 1\n",
            "[Wat]\n",
            "Address = 10.6.0.1/24\n",
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }
}
