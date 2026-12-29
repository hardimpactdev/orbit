//! What a table says about a connection that would start now: its own rules, read back from the kernel, applied to one
//! packet. So the answer to "does anything still admit this connection?" is never a second opinion about the policy.
//!
//! Some of a packet is unknown here, such as its mark. A rule that asks about it may match or not. An accept that may match
//! counts, and a drop that may match does not: a connection is only called refused when it certainly is.

use std::net::{IpAddr, SocketAddr};

use crate::nft::{
    Base, CmpOp, CtKey, Expr, MetaKey, NFPROTO_IPV4, NFPROTO_IPV6, REG32, SetKind, Verdict,
};
use crate::policy::Protocol;
use crate::store::Live;

/// `ct state new` as the kernel loads it.
const NEW: u32 = 8;
const REGISTERS: usize = 16 * 4;

/// The first packet of a connection, as one of the table's chains would see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packet<'a> {
    /// The interface it comes in on.
    pub enters: &'a str,
    /// The interface it leaves on, for one that is forwarded.
    pub leaves: Option<&'a str>,
    /// TCP or UDP.
    pub protocol: Protocol,
    /// Who sent it.
    pub source: SocketAddr,
    /// Where it goes after DNAT.
    pub destination: SocketAddr,
    /// Where its sender addressed it.
    pub addressed: SocketAddr,
    /// `ct status`.
    pub status: u32,
}

/// Whether `live` would let `packet` through. A table that is not loaded lets everything through.
#[must_use]
pub fn admits(live: &Live, packet: &Packet<'_>) -> bool {
    let name = if packet.leaves.is_some() {
        "forward"
    } else {
        "input"
    };
    let Some(chain) = live.chains.iter().find(|chain| chain.name == name) else {
        return true;
    };
    for rule in live.rules.iter().filter(|rule| rule.chain == name) {
        let mut registers = Registers([None; REGISTERS]);
        let mut certain = true;
        for expr in &rule.exprs {
            match registers.step(live, packet, expr) {
                Step::Next => {}
                Step::Perhaps => certain = false,
                Step::Verdict(Verdict::Accept) => return true,
                Step::Verdict(Verdict::Drop) if certain => return false,
                Step::NoMatch | Step::Verdict(Verdict::Drop) => break,
            }
        }
    }
    !chain.base.is_some_and(|(_, _, drops)| drops)
}

/// The registers byte by byte. None is what this side of the kernel cannot know.
struct Registers([Option<u8>; REGISTERS]);

enum Step<'a> {
    Next,
    /// The rule goes on only if something unknown is so.
    Perhaps,
    NoMatch,
    Verdict(&'a Verdict),
}

impl Registers {
    fn step<'e>(&mut self, live: &Live, packet: &Packet<'_>, expr: &'e Expr) -> Step<'e> {
        match expr {
            Expr::Meta { key, dreg } => self.load(*dreg, &meta(packet, *key)),
            Expr::Payload {
                dreg,
                base,
                offset,
                len,
            } => {
                let header = header(packet, *base);
                let start = index(*offset);
                let bytes: Vec<_> = (start..start + index(*len))
                    .map(|at| header.get(at).copied().flatten())
                    .collect();
                self.load(*dreg, &bytes);
            }
            Expr::Ct {
                dreg,
                key,
                direction,
            } => self.load(*dreg, &conntrack(packet, *key, *direction)),
            Expr::Bitwise { reg, mask, xor } => {
                let at = slot(*reg);
                for (index, (mask, xor)) in mask.iter().zip(xor).enumerate() {
                    if let Some(byte) = self.0.get_mut(at + index) {
                        // A cleared bit is known whatever it was.
                        *byte = match (*byte, mask) {
                            (_, 0) => Some(*xor),
                            (byte, mask) => byte.map(|byte| (byte & mask) ^ xor),
                        };
                    }
                }
            }
            Expr::Cmp { sreg, op, data } => {
                let Some(value) = self.read(*sreg, data.len()) else {
                    return Step::Perhaps;
                };
                let holds = match *op {
                    CmpOp::EQ => value == *data,
                    CmpOp::NEQ => value != *data,
                    CmpOp::LTE => value <= *data,
                    CmpOp::GTE => value >= *data,
                    _ => return Step::Perhaps,
                };
                if !holds {
                    return Step::NoMatch;
                }
            }
            Expr::Lookup { set, key } => {
                let known = live.sets.iter().find(|known| known.name == *set);
                let Some(known) = known.filter(|known| known.kind != SetKind::Dynamic) else {
                    return Step::Perhaps;
                };
                let Some(value) = self.read(*key, index(known.key_len)) else {
                    return Step::Perhaps;
                };
                let held = live.elements.iter().any(|(name, element)| {
                    name == set && element.key == value && element.expires_ms != Some(0)
                });
                if !held {
                    return Step::NoMatch;
                }
            }
            Expr::Counter | Expr::Record { .. } | Expr::SetMark => {}
            Expr::Verdict(verdict) => return Step::Verdict(verdict),
            Expr::Other(_) => return Step::Perhaps,
        }
        Step::Next
    }

    /// Loads `bytes`, with zeros up to the end of the last register as the kernel does.
    fn load(&mut self, register: u32, bytes: &[Option<u8>]) {
        let at = slot(register);
        for index in 0..bytes.len().next_multiple_of(4) {
            if let Some(byte) = self.0.get_mut(at + index) {
                *byte = bytes.get(index).copied().unwrap_or(Some(0));
            }
        }
    }

    fn read(&self, register: u32, len: usize) -> Option<Vec<u8>> {
        let at = slot(register);
        self.0.get(at..at + len)?.iter().copied().collect()
    }
}

/// A number of the kernel's as a place in memory. One that does not fit is past every end.
fn index(number: u32) -> usize {
    usize::try_from(number).unwrap_or(usize::MAX / 8)
}

fn slot(register: u32) -> usize {
    index(register.saturating_sub(REG32)) * 4
}

fn known(bytes: &[u8]) -> Vec<Option<u8>> {
    bytes.iter().copied().map(Some).collect()
}

fn address(ip: IpAddr) -> Vec<u8> {
    match ip {
        IpAddr::V4(ip) => ip.octets().to_vec(),
        IpAddr::V6(ip) => ip.octets().to_vec(),
    }
}

fn number(protocol: Protocol) -> u8 {
    match protocol {
        Protocol::Tcp => 6,
        Protocol::Udp => 17,
    }
}

fn meta(packet: &Packet<'_>, key: MetaKey) -> Vec<Option<u8>> {
    let interface = |name: &str| {
        let mut bytes = name.as_bytes().to_vec();
        bytes.resize(16, 0);
        known(&bytes)
    };
    match key {
        MetaKey::IIFNAME => interface(packet.enters),
        MetaKey::OIFNAME => interface(packet.leaves.unwrap_or_default()),
        MetaKey::NFPROTO if packet.source.is_ipv4() => known(&[NFPROTO_IPV4]),
        MetaKey::NFPROTO => known(&[NFPROTO_IPV6]),
        MetaKey::L4PROTO => known(&[number(packet.protocol)]),
        // The longest value any of the others has.
        _ => vec![None; 16],
    }
}

fn header(packet: &Packet<'_>, base: Base) -> Vec<Option<u8>> {
    if base == Base::TRANSPORT {
        return [packet.source, packet.destination]
            .iter()
            .flat_map(|end| known(&end.port().to_be_bytes()))
            .collect();
    }
    let addresses = if packet.source.is_ipv4() { 12 } else { 8 };
    let mut out = vec![None; addresses];
    for end in [packet.source, packet.destination] {
        out.extend(known(&address(end.ip())));
    }
    out
}

fn conntrack(packet: &Packet<'_>, key: CtKey, direction: Option<u8>) -> Vec<Option<u8>> {
    let original = direction == Some(0);
    match key {
        CtKey::STATE => known(&NEW.to_ne_bytes()),
        CtKey::STATUS => known(&packet.status.to_ne_bytes()),
        CtKey::DIRECTION => known(&[0]),
        CtKey::PROTOCOL => known(&[number(packet.protocol)]),
        CtKey::PROTO_DST if original => known(&packet.addressed.port().to_be_bytes()),
        CtKey::SRC_IP | CtKey::SRC_IP6 if original => known(&address(packet.source.ip())),
        CtKey::DST_IP if original => known(&address(packet.addressed.ip())),
        _ => vec![None; 16],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nft::Ruleset;
    use crate::policy::{self, HostPolicy, ServicePort, grants::Grant};
    use crate::rules;

    fn live(host: &HostPolicy, rules: &[rules::FirewallRule], grants: &[Grant]) -> Live {
        let (input, forward) = rules::table_rules(rules);
        let Ruleset {
            comment,
            sets,
            mut elements,
            chains,
            rules,
            ..
        } = policy::render_with_policy("t", &input, &forward, host).unwrap();
        elements.extend(policy::grants::elements(grants).unwrap());
        Live {
            present: true,
            comment: Some(comment),
            sets,
            elements,
            chains,
            rules,
            packets: Vec::new(),
        }
    }

    fn rule(id: u64, action: rules::Verdict, port: &str, source: &str) -> rules::FirewallRule {
        rules::FirewallRule {
            id,
            action,
            port: port.into(),
            protocol: rules::Transport::Tcp,
            source: source.into(),
        }
    }

    fn to_host(source: &str, destination: &str) -> Packet<'static> {
        let destination = destination.parse().unwrap();
        Packet {
            enters: "eth0",
            leaves: None,
            protocol: Protocol::Tcp,
            source: source.parse().unwrap(),
            destination,
            addressed: destination,
            status: 0,
        }
    }

    #[test]
    fn a_live_table_judges_a_new_connection_as_the_kernel_would() {
        let mut host = HostPolicy::enforce();
        host.wireguard_interface = Some("wg0".into());
        host.role_ports.push(ServicePort {
            label: "https".into(),
            protocol: Protocol::Tcp,
            port: 443,
        });
        let grant = Grant {
            interface: Some("eth0".into()),
            source: [192, 168, 6, 11].into(),
            destination: [192, 168, 6, 10].into(),
            port: 4460.try_into().unwrap(),
            end: None,
        };
        let rules = [
            rule(1, rules::Verdict::Allow, "8000:8010", "203.0.113.0/24"),
            rule(2, rules::Verdict::Deny, "443", "203.0.113.7"),
            rule(3, rules::Verdict::Allow, "9000", "2001:db8::/64"),
        ];
        let live = live(&host, &rules, &[grant]);
        for (source, destination, admitted) in [
            ("203.0.113.9:50000", "192.0.2.1:8005", true),
            ("203.0.113.9:50000", "192.0.2.1:8011", false),
            ("198.51.100.1:50000", "192.0.2.1:8005", false),
            ("198.51.100.1:50000", "192.0.2.1:443", true),
            ("203.0.113.7:50000", "192.0.2.1:443", false),
            ("[2001:db8::5]:50000", "[2001:db8:1::1]:9000", true),
            ("[2001:db9::5]:50000", "[2001:db8:1::1]:9000", false),
            ("192.168.6.11:50000", "192.168.6.10:4460", true),
            ("192.168.6.12:50000", "192.168.6.10:4460", false),
            ("192.168.6.11:50000", "192.168.6.10:4461", false),
            ("192.168.6.11:50000", "192.0.2.1:4460", false),
        ] {
            let packet = to_host(source, destination);
            assert_eq!(admits(&live, &packet), admitted, "{source} {destination}");
        }
        let tunnel = Packet {
            enters: "wg0",
            ..to_host("10.44.0.2:50000", "10.44.0.1:4460")
        };
        assert!(
            admits(&live, &tunnel),
            "legacy access opens WireGuard whole"
        );
        assert!(admits(
            &Live::default(),
            &to_host("203.0.113.9:1", "192.0.2.1:1")
        ));
    }

    #[test]
    fn a_docker_flow_is_judged_by_the_address_its_client_named() {
        const DNAT: u32 = 1 << 5;
        let host = HostPolicy::enforce();
        let rules = [rule(1, rules::Verdict::Allow, "15432", "203.0.113.0/24")];
        let live = live(&host, &rules, &[]);
        let packet = |source: &str, addressed: &str| Packet {
            leaves: Some("docker0"),
            destination: "172.17.0.2:5432".parse().unwrap(),
            addressed: addressed.parse().unwrap(),
            status: DNAT,
            ..to_host(source, addressed)
        };
        for (source, addressed, admitted) in [
            ("203.0.113.9:50000", "192.0.2.1:15432", true),
            ("203.0.113.9:50000", "192.0.2.1:5432", false),
            ("198.51.100.1:50000", "192.0.2.1:15432", false),
        ] {
            let packet = packet(source, addressed);
            assert_eq!(admits(&live, &packet), admitted, "{source} {addressed}");
        }
    }

    #[test]
    fn a_rule_about_something_unknown_keeps_the_connection() {
        let mut host = HostPolicy::enforce();
        let marked = Packet {
            enters: "docker0",
            ..to_host("172.17.0.2:50000", "172.17.0.1:3128")
        };
        assert!(!admits(&live(&host, &[], &[]), &marked));
        host.confined_process_ports = true;
        assert!(admits(&live(&host, &[], &[]), &marked));
    }
}
