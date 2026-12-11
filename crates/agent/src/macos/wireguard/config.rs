//! The strict WireGuard `.conf` parser of the macOS agent.
//!
//! The agent runs the tunnel itself, so a config is data only: no hooks, no routing-table directives and no key the
//! parser does not know. Every value is parsed into a typed field, so no free text reaches a system command.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use base64::Engine as _;
use zeroize::Zeroizing;

use super::routes::Cidr;

/// The MTU `wg-quick` and the WireGuard apps use when a config sets none.
pub const DEFAULT_MTU: u16 = 1420;

/// The smallest MTU that still carries IPv6.
const MIN_MTU: u16 = 1280;

/// `wg-quick` directives the agent never accepts: the four hooks run shell commands as root, and `Table` steers
/// the host's routing.
const FORBIDDEN_DIRECTIVES: [&str; 5] = ["PreUp", "PostUp", "PreDown", "PostDown", "Table"];

/// A parsed, checked WireGuard config.
#[derive(Clone, PartialEq, Eq)]
pub struct WgConfig {
    pub interface: InterfaceConfig,
    pub peers: Vec<PeerConfig>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct InterfaceConfig {
    pub private_key: Zeroizing<[u8; 32]>,
    /// The tunnel addresses with their prefix, IPv4 and IPv6.
    pub addresses: Vec<(IpAddr, u8)>,
    pub dns: DnsConfig,
    pub mtu: u16,
    pub listen_port: Option<u16>,
}

/// `DNS =` as `wg-quick` reads it: addresses are servers, names are search domains.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DnsConfig {
    pub servers: Vec<IpAddr>,
    pub search: Vec<String>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct PeerConfig {
    pub public_key: [u8; 32],
    pub preshared_key: Option<Zeroizing<[u8; 32]>>,
    pub allowed_ips: Vec<Cidr>,
    pub endpoint: Option<Endpoint>,
    pub persistent_keepalive: Option<u16>,
}

/// A peer's `Endpoint`: a literal socket address, or a DNS name the tunnel resolves and resolves again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Endpoint {
    Addr(SocketAddr),
    Host(String, u16),
}

// Keys stay out of logs and panics.
impl fmt::Debug for WgConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WgConfig")
            .field("addresses", &self.interface.addresses)
            .field("dns", &self.interface.dns)
            .field("mtu", &self.interface.mtu)
            .field("listen_port", &self.interface.listen_port)
            .field("peers", &self.peers)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for InterfaceConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InterfaceConfig")
            .field("addresses", &self.addresses)
            .field("mtu", &self.mtu)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for PeerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PeerConfig")
            .field("allowed_ips", &self.allowed_ips)
            .field("endpoint", &self.endpoint)
            .field("persistent_keepalive", &self.persistent_keepalive)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    None,
    Interface,
    Peer,
}

#[derive(Default)]
struct PartialInterface {
    private_key: Option<Zeroizing<[u8; 32]>>,
    addresses: Option<Vec<(IpAddr, u8)>>,
    dns: Option<DnsConfig>,
    mtu: Option<u16>,
    listen_port: Option<u16>,
}

#[derive(Default)]
struct PartialPeer {
    public_key: Option<[u8; 32]>,
    preshared_key: Option<Zeroizing<[u8; 32]>>,
    allowed_ips: Option<Vec<Cidr>>,
    endpoint: Option<Endpoint>,
    persistent_keepalive: Option<u16>,
}

/// Checks a WireGuard config before the agent stores or runs it.
pub fn validate_config(config_text: &str) -> Result<(), String> {
    parse_config(config_text).map(|_| ())
}

/// Parses and checks a WireGuard config.
///
/// Keys are read the way `wg-quick` reads them (comment removed, text before the first `=`, trimmed, any case), and
/// a forbidden key is refused in every section, so no difference in section parsing can let one through.
pub fn parse_config(config_text: &str) -> Result<WgConfig, String> {
    // bash drops NUL bytes when `wg-quick` reads a line, so `Post\0Up` would become `PostUp` there.
    if config_text
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    {
        return Err("WireGuard config must not contain control characters".into());
    }

    let mut section = Section::None;
    let mut interface: Option<PartialInterface> = None;
    let mut peers: Vec<PartialPeer> = Vec::new();

    for (index, raw) in config_text.split('\n').enumerate() {
        let line_no = index + 1;
        let line = raw.split('#').next().unwrap_or_default().trim();
        let key = line.split('=').next().unwrap_or_default().trim();
        if let Some(directive) = FORBIDDEN_DIRECTIVES
            .iter()
            .find(|d| d.eq_ignore_ascii_case(key))
        {
            return Err(format!("WireGuard config must not set {directive}"));
        }
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            if line.eq_ignore_ascii_case("[Interface]") {
                if interface.is_some() {
                    return Err("WireGuard config must have one [Interface] section".into());
                }
                interface = Some(PartialInterface::default());
                section = Section::Interface;
            } else if line.eq_ignore_ascii_case("[Peer]") {
                peers.push(PartialPeer::default());
                section = Section::Peer;
            } else {
                return Err(format!("line {line_no}: unknown section {line}"));
            }
            continue;
        }
        let Some((_, value)) = line.split_once('=') else {
            return Err(format!("line {line_no}: expected Key = Value"));
        };
        let value = value.trim();
        if value.is_empty() {
            return Err(format!("line {line_no}: {key} has no value"));
        }
        if let Some(c) = value.chars().find(|c| !value_char(*c)) {
            return Err(format!("line {line_no}: {key} contains {c:?}"));
        }
        let key = key.to_ascii_lowercase();
        match section {
            Section::None => return Err(format!("line {line_no}: {key} is outside a section")),
            Section::Interface => {
                let iface = interface
                    .as_mut()
                    .expect("the [Interface] section was opened");
                set_interface_key(iface, &key, value)
                    .map_err(|e| format!("line {line_no}: {e}"))?;
            }
            Section::Peer => {
                let peer = peers.last_mut().expect("a [Peer] section was opened");
                set_peer_key(peer, &key, value).map_err(|e| format!("line {line_no}: {e}"))?;
            }
        }
    }

    let Some(iface) = interface else {
        return Err("WireGuard config must contain an [Interface] section".into());
    };
    let interface = InterfaceConfig {
        private_key: iface.private_key.ok_or("[Interface] needs a PrivateKey")?,
        addresses: iface
            .addresses
            .filter(|a| !a.is_empty())
            .ok_or("[Interface] needs an Address")?,
        dns: iface.dns.unwrap_or_default(),
        mtu: iface.mtu.unwrap_or(DEFAULT_MTU),
        listen_port: iface.listen_port,
    };
    let mut parsed_peers = Vec::with_capacity(peers.len());
    for (index, peer) in peers.into_iter().enumerate() {
        let n = index + 1;
        let public_key = peer
            .public_key
            .ok_or_else(|| format!("[Peer] {n} needs a PublicKey"))?;
        if parsed_peers
            .iter()
            .any(|p: &PeerConfig| p.public_key == public_key)
        {
            return Err(format!(
                "[Peer] {n} repeats the PublicKey of an earlier peer"
            ));
        }
        parsed_peers.push(PeerConfig {
            public_key,
            preshared_key: peer.preshared_key,
            allowed_ips: peer.allowed_ips.unwrap_or_default(),
            endpoint: peer.endpoint,
            persistent_keepalive: peer.persistent_keepalive,
        });
    }
    if parsed_peers.is_empty() {
        return Err("WireGuard config must contain a [Peer] section".into());
    }
    Ok(WgConfig {
        interface,
        peers: parsed_peers,
    })
}

/// The characters a value may hold: keys (base64), addresses, CIDRs, host names, ports and list commas. No shell
/// metacharacter passes.
fn value_char(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || matches!(
            c,
            '+' | '/' | '=' | '.' | ':' | ',' | '[' | ']' | '-' | ' ' | '\t' | '\r'
        )
}

fn set_once<T>(slot: &mut Option<T>, key: &str, value: T) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!("{key} is set twice"));
    }
    *slot = Some(value);
    Ok(())
}

/// `Address`, `DNS` and `AllowedIPs` may repeat in `wg-quick`, adding to the list.
fn extend<T>(slot: &mut Option<Vec<T>>, items: Vec<T>) {
    slot.get_or_insert_with(Vec::new).extend(items);
}

fn set_interface_key(iface: &mut PartialInterface, key: &str, value: &str) -> Result<(), String> {
    match key {
        "privatekey" => set_once(
            &mut iface.private_key,
            "PrivateKey",
            Zeroizing::new(parse_key(value)?),
        ),
        "address" => {
            let list = split_list(value)
                .map(parse_address)
                .collect::<Result<Vec<_>, _>>()?;
            extend(&mut iface.addresses, list);
            Ok(())
        }
        "dns" => {
            let dns = iface.dns.get_or_insert_with(DnsConfig::default);
            for item in split_list(value) {
                if let Ok(ip) = item.parse::<IpAddr>() {
                    dns.servers.push(ip);
                } else if valid_dns_name(item) {
                    dns.search.push(item.to_ascii_lowercase());
                } else {
                    return Err(format!(
                        "DNS entry {item:?} is neither an address nor a domain"
                    ));
                }
            }
            Ok(())
        }
        "mtu" => {
            let mtu: u16 = value
                .parse()
                .map_err(|_| format!("MTU {value:?} is not a number"))?;
            if mtu < MIN_MTU {
                return Err(format!("MTU must be at least {MIN_MTU}"));
            }
            set_once(&mut iface.mtu, "MTU", mtu)
        }
        "listenport" => {
            let port: u16 = value
                .parse()
                .map_err(|_| format!("ListenPort {value:?} is not a port"))?;
            set_once(&mut iface.listen_port, "ListenPort", port)
        }
        other => Err(format!("[Interface] does not support {other}")),
    }
}

fn set_peer_key(peer: &mut PartialPeer, key: &str, value: &str) -> Result<(), String> {
    match key {
        "publickey" => set_once(&mut peer.public_key, "PublicKey", parse_key(value)?),
        "presharedkey" => set_once(
            &mut peer.preshared_key,
            "PresharedKey",
            Zeroizing::new(parse_key(value)?),
        ),
        "allowedips" => {
            let list = split_list(value)
                .map(|item| item.parse::<Cidr>())
                .collect::<Result<Vec<_>, _>>()?;
            extend(&mut peer.allowed_ips, list);
            Ok(())
        }
        "endpoint" => set_once(&mut peer.endpoint, "Endpoint", parse_endpoint(value)?),
        "persistentkeepalive" => {
            let secs = if value.eq_ignore_ascii_case("off") {
                0
            } else {
                value.parse::<u16>().map_err(|_| {
                    format!("PersistentKeepalive {value:?} is not a number of seconds")
                })?
            };
            set_once(&mut peer.persistent_keepalive, "PersistentKeepalive", secs)?;
            if secs == 0 {
                peer.persistent_keepalive = None;
            }
            Ok(())
        }
        other => Err(format!("[Peer] does not support {other}")),
    }
}

fn split_list(value: &str) -> impl Iterator<Item = &str> {
    value.split(',').map(str::trim).filter(|s| !s.is_empty())
}

fn parse_key(value: &str) -> Result<[u8; 32], String> {
    let bytes = Zeroizing::new(
        base64::engine::general_purpose::STANDARD
            .decode(value)
            .map_err(|_| "a key must be 32 bytes in base64".to_owned())?,
    );
    <[u8; 32]>::try_from(bytes.as_slice())
        .map_err(|_| "a key must be 32 bytes in base64".to_owned())
}

/// An interface address with its prefix; a bare address is a host address (`/32` or `/128`).
fn parse_address(item: &str) -> Result<(IpAddr, u8), String> {
    let cidr: Cidr = item.parse()?;
    let ip: IpAddr = item
        .split('/')
        .next()
        .unwrap_or_default()
        .parse()
        .map_err(|_| format!("{item:?} is not an address"))?;
    if ip.is_unspecified() || ip.is_multicast() {
        return Err(format!("{item:?} is not a host address"));
    }
    Ok((ip, cidr.prefix))
}

fn parse_endpoint(value: &str) -> Result<Endpoint, String> {
    if let Ok(addr) = value.parse::<SocketAddr>() {
        if addr.port() == 0 {
            return Err(format!("Endpoint {value:?} needs a port"));
        }
        return Ok(Endpoint::Addr(addr));
    }
    let (host, port) = value
        .rsplit_once(':')
        .ok_or_else(|| format!("Endpoint {value:?} must be host:port"))?;
    let port: u16 = port
        .parse()
        .ok()
        .filter(|p| *p != 0)
        .ok_or_else(|| format!("Endpoint {value:?} has no valid port"))?;
    if host.starts_with('[') || host.parse::<Ipv4Addr>().is_ok() || host.parse::<Ipv6Addr>().is_ok()
    {
        return Err(format!("Endpoint {value:?} is not a valid address"));
    }
    if !valid_dns_name(host) {
        return Err(format!("Endpoint host {host:?} is not a valid DNS name"));
    }
    Ok(Endpoint::Host(host.to_ascii_lowercase(), port))
}

fn valid_dns_name(name: &str) -> bool {
    let name = name.strip_suffix('.').unwrap_or(name);
    (1..=253).contains(&name.len())
        && name.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
        // A name of digits and dots only is a malformed address, not a host.
        && !name.chars().all(|c| c.is_ascii_digit() || c == '.')
}

/// The first interface address of a stored config, for the network list. Lenient: the list shows configs that a
/// newer agent would refuse to run.
pub fn parse_interface_address(config_text: &str) -> Option<String> {
    let mut in_interface = false;
    for raw in config_text.lines() {
        let line = raw.trim();
        if line.starts_with('[') {
            in_interface = line.eq_ignore_ascii_case("[Interface]");
            continue;
        }
        if !in_interface {
            continue;
        }
        if let Some((k, v)) = line.split_once('=')
            && k.trim().eq_ignore_ascii_case("Address")
        {
            let first = v.split(',').next()?.trim();
            return Some(first.split('/').next()?.trim().to_owned());
        }
    }
    None
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    // Valid x25519 keys in base64. Only tests use them.
    pub(crate) const KEY_A: &str = "+NPQcuzZ3QCwQS9EmrPeLMNElFiWqoMU/kOXySjukKw=";
    pub(crate) const KEY_B: &str = "DII9OX2SIjj1FA1UTRN2OpoLMojiAwyTZDbbM5K6FGQ=";
    pub(crate) const KEY_C: &str = "aZrqjFTTtI59yZb5rIJYtJOhZe8/CiUmeWw19G4RTKw=";

    pub(crate) fn safe() -> String {
        format!(
            "[Interface]\nPrivateKey = {KEY_A}\nAddress = 10.44.0.6/32\nDNS = 10.44.0.1\nMTU = 1380\n\
             # PostUp = a comment is not a directive\n[Peer]\nPublicKey = {KEY_B}\nAllowedIPs = 10.44.0.0/24\n\
             Endpoint = 203.0.113.7:51820\n"
        )
    }

    #[test]
    fn parses_ipv4_ipv6_multiple_peers_psk_keepalive_dns_and_mtu() {
        let text = format!(
            "[Interface]\n\
             PrivateKey = {KEY_A}\n\
             Address = 10.44.0.6/32, fd44::6/128\n\
             DNS = 10.44.0.1, fd44::1, orbit, Example.Internal\n\
             MTU = 1380\n\
             ListenPort = 51900\n\
             \n\
             [Peer]\n\
             PublicKey = {KEY_B}\n\
             PresharedKey = {KEY_C}\n\
             AllowedIPs = 10.44.0.0/16, fd44::/64\n\
             Endpoint = vpn.example.com:51820\n\
             PersistentKeepalive = 25\n\
             [peer]\n\
             publickey={KEY_C}\n\
             allowedips = 0.0.0.0/0,::/0\n\
             endpoint = [2001:db8::1]:443\n"
        );
        let cfg = parse_config(&text).unwrap();
        assert_eq!(
            cfg.interface.addresses,
            vec![
                ("10.44.0.6".parse().unwrap(), 32),
                ("fd44::6".parse().unwrap(), 128)
            ]
        );
        assert_eq!(cfg.interface.dns.servers.len(), 2);
        assert_eq!(cfg.interface.dns.search, ["orbit", "example.internal"]);
        assert_eq!(cfg.interface.mtu, 1380);
        assert_eq!(cfg.interface.listen_port, Some(51900));
        assert_eq!(cfg.peers.len(), 2);
        let first = &cfg.peers[0];
        assert!(first.preshared_key.is_some());
        assert_eq!(first.persistent_keepalive, Some(25));
        assert_eq!(
            first.endpoint,
            Some(Endpoint::Host("vpn.example.com".into(), 51820))
        );
        assert_eq!(
            first.allowed_ips,
            vec![
                "10.44.0.0/16".parse().unwrap(),
                "fd44::/64".parse().unwrap()
            ]
        );
        let second = &cfg.peers[1];
        assert_eq!(
            second.endpoint,
            Some(Endpoint::Addr("[2001:db8::1]:443".parse().unwrap()))
        );
        assert_eq!(second.persistent_keepalive, None);
        assert!(!format!("{cfg:?}").contains(KEY_A), "Debug leaks a key");
    }

    #[test]
    fn defaults_the_mtu_and_takes_literal_ipv4_endpoints() {
        let cfg = parse_config(&format!(
            "[Interface]\nPrivateKey = {KEY_A}\nAddress = 10.44.0.6\n[Peer]\nPublicKey = {KEY_B}\nAllowedIPs = 10.44.0.1\n\
             Endpoint = 198.51.100.4:51820\nPersistentKeepalive = off\n"
        ))
        .unwrap();
        assert_eq!(cfg.interface.mtu, DEFAULT_MTU);
        assert_eq!(cfg.interface.addresses[0].1, 32);
        assert_eq!(cfg.peers[0].allowed_ips[0].prefix, 32);
        assert_eq!(cfg.peers[0].persistent_keepalive, None);
        assert_eq!(
            cfg.peers[0].endpoint,
            Some(Endpoint::Addr("198.51.100.4:51820".parse().unwrap()))
        );
    }

    #[test]
    fn accepts_a_plain_config_and_refuses_root_hooks_and_table() {
        let safe = safe();
        assert_eq!(validate_config(&safe), Ok(()));
        assert!(
            validate_config("PrivateKey = x\n").is_err(),
            "no [Interface]"
        );

        for unsafe_line in [
            "PreUp = touch /tmp/pwned",
            "PostUp = touch /tmp/pwned",
            "PreDown = touch /tmp/pwned",
            "PostDown = touch /tmp/pwned",
            "Table = off",
            // The spellings `wg-quick` also takes: any case, padding, no spaces, a comment before the `=`.
            "  pOsTuP\t=touch /tmp/pwned",
            "PostUp#x = touch /tmp/pwned",
            "PostUp=touch /tmp/pwned\r",
            "Post\0Up = touch /tmp/pwned",
            // A hook is refused in every section.
            "[Peer]\nPostUp = touch /tmp/pwned",
        ] {
            let config = format!("{safe}{unsafe_line}\n");
            assert!(
                validate_config(&config).is_err(),
                "accepted {unsafe_line:?}"
            );
        }
        let err = validate_config(&format!("{safe}PostUp = x\n")).unwrap_err();
        assert!(err.contains("must not set PostUp"), "{err}");
    }

    #[test]
    fn refuses_unknown_keys_bad_values_and_shell_metacharacters() {
        let base = format!("[Interface]\nPrivateKey = {KEY_A}\nAddress = 10.44.0.6/32\n");
        let peer = format!("[Peer]\nPublicKey = {KEY_B}\nAllowedIPs = 10.44.0.0/24\n");
        for (iface_extra, peer_extra) in [
            ("FwMark = 51820\n", ""),
            ("SaveConfig = true\n", ""),
            ("Address = 10.44.0.300/32\n", ""),
            ("Address = 10.44.0.6/33\n", ""),
            ("Address = fd44::6/129\n", ""),
            ("MTU = 500\n", ""),
            ("MTU = lots\n", ""),
            ("ListenPort = 70000\n", ""),
            ("DNS = 10.44.0.1; rm -rf /\n", ""),
            ("DNS = $(id)\n", ""),
            ("PrivateKey = YWJj\n", ""),
            ("", "AllowedIPs = 10.0.0.0/8 `id`\n"),
            ("", "AllowedIPs = 10.0.0.0/40\n"),
            ("", "Endpoint = host\n"),
            ("", "Endpoint = host:0\n"),
            ("", "Endpoint = bad_host!:51820\n"),
            ("", "Endpoint = [2001:db8::1:51820\n"),
            ("", "PersistentKeepalive = soon\n"),
            ("", "Unknown = 1\n"),
            ("", "PublicKey = not-base64\n"),
        ] {
            let text = format!("{base}{iface_extra}{peer}{peer_extra}");
            assert!(
                parse_config(&text).is_err(),
                "accepted {iface_extra}{peer_extra}"
            );
        }
        assert!(parse_config(&base).is_err(), "no [Peer]");
        assert!(
            parse_config(&format!("{peer}{base}")).is_ok(),
            "section order is free"
        );
        assert!(
            parse_config(&format!("{base}{peer}{peer}")).is_err(),
            "a repeated peer key is refused"
        );
        assert!(
            parse_config(&format!("{base}{base}{peer}")).is_err(),
            "two [Interface] sections"
        );
        assert!(parse_config(&format!("[Wat]\n{base}{peer}")).is_err());
        assert!(parse_config(&format!("Address = 1.2.3.4\n{base}{peer}")).is_err());
    }

    #[test]
    fn reads_the_first_interface_address_for_the_list() {
        assert_eq!(
            parse_interface_address(&safe()).as_deref(),
            Some("10.44.0.6")
        );
        assert_eq!(parse_interface_address("[Peer]\nAddress = 1.2.3.4\n"), None);
    }
}
