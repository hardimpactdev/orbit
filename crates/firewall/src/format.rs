//! Human-readable `nft`-style formatting of an Orbit [`Ruleset`].
//!
//! Formats the exact netlink IR built by [`crate::policy::render_with_policy`] without shelling
//! out to `nft` or touching the kernel.

use std::fmt::Write as _;

use crate::nft::{
    Base, Chain, CmpOp, CtKey, Expr, Hook, MetaKey, NFPROTO_IPV4, NFPROTO_IPV6, Rule, Ruleset,
    SetKind, TYPE_GRANT, TYPE_IFNAME, TYPE_IPV4, TYPE_IPV6, Verdict,
};
use crate::policy::{Family, address_text, interface_text};

/// Formats a [`Ruleset`] in `nft list table` syntax, preserving chain and rule order.
#[must_use]
pub fn ruleset(table: &Ruleset) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "table inet {} {{", table.table);
    if !table.comment.is_empty() {
        let _ = writeln!(out, "\tcomment \"{}\"", table.comment);
    }
    for set in &table.sets {
        let _ = writeln!(out, "\tset {} {{", set.name);
        let _ = writeln!(out, "\t\ttype {}", key_type(set.key_type));
        if set.kind != SetKind::Fixed {
            let _ = writeln!(out, "\t\tflags timeout");
        }
        let members: Vec<_> = table
            .elements
            .iter()
            .filter(|(name, element)| *name == set.name && element.expires_ms.is_none())
            .filter_map(|(_, element)| match set.key_type {
                TYPE_GRANT => grant_text(&element.key),
                _ => address_text(&element.key, None),
            })
            .collect();
        if !members.is_empty() {
            let _ = writeln!(out, "\t\telements = {{ {} }}", members.join(", "));
        }
        let _ = writeln!(out, "\t}}\n");
    }
    for (idx, chain) in table.chains.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        write_chain(&mut out, chain, &table.rules);
    }
    out.push('}');
    out
}

/// `"wg0" . 10.44.0.2 . 10.44.0.1 . 4460`.
fn grant_text(key: &[u8]) -> Option<String> {
    let (interface, rest) = key.split_at_checked(16)?;
    let (source, rest) = rest.split_at_checked(4)?;
    let (destination, port) = rest.split_at_checked(4)?;
    let port = u16::from_be_bytes(port.get(..2)?.try_into().ok()?);
    Some(format!(
        "\"{}\" . {} . {} . {port}",
        interface_text(interface),
        address_text(source, None)?,
        address_text(destination, None)?,
    ))
}

/// The `nft` name of a set's key type. The policy table has these.
fn key_type(number: u32) -> String {
    match number {
        13 => "inet_service".into(),
        TYPE_IFNAME => "ifname".into(),
        TYPE_IPV4 => "ipv4_addr".into(),
        TYPE_IPV6 => "ipv6_addr".into(),
        TYPE_GRANT => "ifname . ipv4_addr . ipv4_addr . inet_service".into(),
        other => other.to_string(),
    }
}

/// Formats a single [`Rule`] as one `nft` statement line (without leading indentation).
fn rule(r: &Rule) -> String {
    let mut parts = format_exprs(&r.exprs);
    if !r.comment.is_empty() {
        parts.push(format!("comment \"{}\"", r.comment));
    }
    parts.join(" ")
}

fn write_chain(out: &mut String, chain: &Chain, all_rules: &[Rule]) {
    let _ = writeln!(out, "\tchain {} {{", chain.name);
    if let Some((hook, priority, drop)) = chain.base {
        let hook_name = match hook {
            Hook::INPUT => "input",
            Hook::FORWARD => "forward",
            Hook::OUTPUT => "output",
            Hook::PREROUTING => "prerouting",
            _ => "unknown",
        };
        let prio = match priority.cmp(&0) {
            std::cmp::Ordering::Equal => "filter".into(),
            std::cmp::Ordering::Less => format!("filter - {}", priority.unsigned_abs()),
            std::cmp::Ordering::Greater => format!("filter + {priority}"),
        };
        let policy = if drop { "drop" } else { "accept" };
        let _ = writeln!(
            out,
            "\t\ttype filter hook {hook_name} priority {prio}; policy {policy};"
        );
    }
    for r in all_rules.iter().filter(|r| r.chain == chain.name) {
        let _ = writeln!(out, "\t\t{}", rule(r));
    }
    let _ = writeln!(out, "\t}}");
}

fn format_exprs(exprs: &[Expr]) -> Vec<String> {
    let mut parts = Vec::new();
    let mut i = 0;
    while i < exprs.len() {
        let rest = &exprs[i..];
        if let Some((text, n)) = match_lookup(rest)
            .or_else(|| match_icmp(rest))
            .or_else(|| match_ip_payload(rest))
            .or_else(|| match_ct_ip(rest))
            .or_else(|| match_simple(rest))
        {
            parts.push(text);
            i += n;
        } else if let Some((l4_parts, n)) = match_l4_ports(rest) {
            parts.extend(l4_parts);
            i += n;
        } else {
            parts.push(format!("{:?}", exprs[i]));
            i += 1;
        }
    }
    parts
}

fn meta_cmp(slice: &[Expr]) -> Option<(MetaKey, CmpOp, &[u8])> {
    match slice {
        [Expr::Meta { key, .. }, Expr::Cmp { op, data, .. }, ..] => Some((*key, *op, data)),
        _ => None,
    }
}

fn nfproto_eq(slice: &[Expr]) -> Option<u8> {
    match meta_cmp(slice)? {
        (MetaKey::NFPROTO, CmpOp::EQ, [p]) => Some(*p),
        _ => None,
    }
}

fn l4proto_eq(slice: &[Expr]) -> Option<u8> {
    match meta_cmp(slice)? {
        (MetaKey::L4PROTO, CmpOp::EQ, [p]) => Some(*p),
        _ => None,
    }
}

fn match_lookup(slice: &[Expr]) -> Option<(String, usize)> {
    match slice {
        [
            Expr::Meta {
                key: MetaKey::IIFNAME,
                ..
            },
            Expr::Lookup { set, .. },
            ..,
        ] => Some((format!("iifname @{set}"), 2)),
        [
            Expr::Meta {
                key: MetaKey::IIFNAME,
                ..
            },
            Expr::Payload {
                base: Base::NETWORK,
                offset: 12,
                len: 8,
                ..
            },
            Expr::Payload {
                base: Base::TRANSPORT,
                offset: 2,
                len: 2,
                ..
            },
            Expr::Lookup { set, .. },
            ..,
        ] => Some((
            format!("iifname . ip saddr . ip daddr . tcp dport @{set}"),
            4,
        )),
        [
            Expr::Meta { .. },
            Expr::Cmp { .. },
            Expr::Payload {
                base: Base::TRANSPORT,
                offset: 2,
                len: 2,
                ..
            },
            Expr::Lookup { set, .. },
            ..,
        ] if l4proto_eq(slice) == Some(6) => Some((format!("tcp dport @{set}"), 4)),
        _ => None,
    }
}

fn match_icmp(slice: &[Expr]) -> Option<(String, usize)> {
    let (keyword, family) = match (nfproto_eq(slice)?, l4proto_eq(slice.get(2..)?)?) {
        (NFPROTO_IPV4, 1) => ("icmp", Family::Four),
        (NFPROTO_IPV6, 58) => ("icmpv6", Family::Six),
        _ => return None,
    };
    let Expr::Payload {
        base: Base::TRANSPORT,
        offset: 0,
        len: 1,
        ..
    } = slice.get(4)?
    else {
        return None;
    };
    let (val, used) = read_u8_range(&slice[5..])?;
    let rendered = match val {
        (a, b) if a == b => icmp_type_name(a, family).map_or_else(|| a.to_string(), str::to_owned),
        (a, b) => format!("{a}-{b}"),
    };
    Some((format!("{keyword} type {rendered}"), 5 + used))
}

fn icmp_type_name(kind: u8, family: Family) -> Option<&'static str> {
    match (family, kind) {
        (Family::Four, 3) => Some("destination-unreachable"),
        (Family::Four, 8) | (Family::Six, 128) => Some("echo-request"),
        (Family::Six, 143) => Some("mld2-listener-report"),
        _ => None,
    }
}

fn match_ip_payload(slice: &[Expr]) -> Option<(String, usize)> {
    let nf = nfproto_eq(slice)?;
    let Expr::Payload {
        base: Base::NETWORK,
        offset,
        len,
        ..
    } = *slice.get(2)?
    else {
        return None;
    };
    let label = match (nf, offset, len) {
        (NFPROTO_IPV4, 12, 4) => "ip saddr",
        (NFPROTO_IPV4, 16, 4) => "ip daddr",
        (NFPROTO_IPV6, 8, 16) => "ip6 saddr",
        (NFPROTO_IPV6, 24, 16) => "ip6 daddr",
        _ => return None,
    };
    let (addr, used) = read_addr(&slice[3..])?;
    Some((format!("{label} {addr}"), 3 + used))
}

fn match_ct_ip(slice: &[Expr]) -> Option<(String, usize)> {
    let (skip, rest) = if nfproto_eq(slice).is_some() {
        (2, &slice[2..])
    } else {
        (0, slice)
    };
    let Expr::Ct {
        key,
        direction: Some(0),
        ..
    } = *rest.first()?
    else {
        return None;
    };
    let label = match key {
        CtKey::SRC_IP => "ct original ip saddr",
        CtKey::SRC_IP6 => "ct original ip6 saddr",
        CtKey::DST_IP => "ct original ip daddr",
        _ => return None,
    };
    let (addr, used) = read_addr(&rest[1..])?;
    Some((format!("{label} {addr}"), skip + 1 + used))
}

fn match_l4_ports(slice: &[Expr]) -> Option<(Vec<String>, usize)> {
    let proto = match l4proto_eq(slice)? {
        6 => "tcp",
        17 => "udp",
        _ => return None,
    };
    let mut out = Vec::new();
    let mut consumed = 2;
    let mut tail = &slice[2..];
    while let [
        Expr::Payload {
            base: Base::TRANSPORT,
            offset: off @ (0 | 2),
            len: 2,
            ..
        },
        after @ ..,
    ] = tail
    {
        let Some((ports, used)) = read_u16_range(after) else {
            break;
        };
        let field = if *off == 0 { "sport" } else { "dport" };
        out.push(format!("{proto} {field} {ports}"));
        consumed += 1 + used;
        tail = &after[used..];
    }
    (!out.is_empty()).then_some((out, consumed))
}

fn match_simple(slice: &[Expr]) -> Option<(String, usize)> {
    // Check `meta l4proto` only when not followed by transport port payloads.
    if l4proto_eq(slice).is_some() && match_l4_ports(slice).is_some() {
        return None;
    }
    if let Some((key, op, data)) = meta_cmp(slice) {
        let rendered = match key {
            MetaKey::IIFNAME | MetaKey::OIFNAME | MetaKey::BRI_IIFNAME => {
                let field = match key {
                    MetaKey::IIFNAME => "iifname",
                    MetaKey::OIFNAME => "oifname",
                    _ => "meta ibrname",
                };
                let name = interface_text(data);
                match op {
                    CmpOp::EQ => format!("{field} \"{name}\""),
                    CmpOp::NEQ => format!("{field} != \"{name}\""),
                    _ => format!("{field} {op:?} \"{name}\""),
                }
            }
            MetaKey::MARK => {
                let val = u32::from_ne_bytes(data.try_into().ok()?);
                match op {
                    CmpOp::EQ => format!("meta mark 0x{val:08x}"),
                    CmpOp::NEQ => format!("meta mark != 0x{val:08x}"),
                    _ => format!("meta mark {op:?} 0x{val:08x}"),
                }
            }
            MetaKey::NFPROTO if op == CmpOp::EQ => match *data {
                [NFPROTO_IPV4] => "meta nfproto ipv4".into(),
                [NFPROTO_IPV6] => "meta nfproto ipv6".into(),
                [n] => format!("meta nfproto {n}"),
                _ => return None,
            },
            MetaKey::L4PROTO if op == CmpOp::EQ => format!("meta l4proto {}", l4_name(data)?),
            _ => return None,
        };
        return Some((rendered, 2));
    }
    match slice {
        [
            Expr::Ct {
                key: key @ (CtKey::STATE | CtKey::STATUS),
                direction: None,
                ..
            },
            Expr::Bitwise { mask, .. },
            Expr::Cmp { op: CmpOp::NEQ, .. },
            ..,
        ] => {
            let bits = u32::from_ne_bytes(mask.as_slice().try_into().ok()?);
            let text = if *key == CtKey::STATE {
                format!("ct state {}", ct_state_names(bits))
            } else if bits == (1 << 5) {
                "ct status dnat".into()
            } else {
                format!("ct status 0x{bits:x}")
            };
            Some((text, 3))
        }
        [
            Expr::Ct {
                key: CtKey::PROTOCOL,
                direction: None,
                ..
            },
            Expr::Cmp {
                op: CmpOp::EQ,
                data,
                ..
            },
            ..,
        ] => Some((format!("ct protocol {}", l4_name(data)?), 2)),
        [
            Expr::Ct {
                key: CtKey::PROTO_DST,
                direction: Some(0),
                ..
            },
            rest @ ..,
        ] => {
            let (ports, used) = read_u16_range(rest)?;
            Some((format!("ct original proto-dst {ports}"), 1 + used))
        }
        [Expr::Counter, ..] => Some(("counter".into(), 1)),
        [Expr::Verdict(Verdict::Accept), ..] => Some(("accept".into(), 1)),
        [Expr::Verdict(Verdict::Drop), ..] => Some(("drop".into(), 1)),
        _ => None,
    }
}

/// The address, network or named set that a loaded address is compared with.
fn read_addr(slice: &[Expr]) -> Option<(String, usize)> {
    match slice {
        [Expr::Lookup { set, .. }, ..] => Some((format!("@{set}"), 1)),
        [
            Expr::Bitwise { mask, .. },
            Expr::Cmp {
                op: CmpOp::EQ,
                data,
                ..
            },
            ..,
        ] => Some((address_text(data, Some(mask))?, 2)),
        [
            Expr::Cmp {
                op: CmpOp::EQ,
                data,
                ..
            },
            ..,
        ] => Some((address_text(data, None)?, 1)),
        _ => None,
    }
}

fn read_u8_range(slice: &[Expr]) -> Option<((u8, u8), usize)> {
    match slice {
        [
            Expr::Cmp {
                op: CmpOp::EQ,
                data,
                ..
            },
            ..,
        ] if data.len() == 1 => Some(((data[0], data[0]), 1)),
        [
            Expr::Cmp {
                op: CmpOp::GTE,
                data: lo,
                ..
            },
            Expr::Cmp {
                op: CmpOp::LTE,
                data: hi,
                ..
            },
            ..,
        ] if lo.len() == 1 && hi.len() == 1 => Some(((lo[0], hi[0]), 2)),
        _ => None,
    }
}

fn read_u16_range(slice: &[Expr]) -> Option<(String, usize)> {
    let u16_be = |d: &[u8]| Some(u16::from_be_bytes(d.try_into().ok()?));
    match slice {
        [
            Expr::Cmp {
                op: CmpOp::EQ,
                data,
                ..
            },
            ..,
        ] => Some((u16_be(data)?.to_string(), 1)),
        [
            Expr::Cmp {
                op: CmpOp::GTE,
                data: lo,
                ..
            },
            Expr::Cmp {
                op: CmpOp::LTE,
                data: hi,
                ..
            },
            ..,
        ] => Some((format!("{}-{}", u16_be(lo)?, u16_be(hi)?), 2)),
        _ => None,
    }
}

fn l4_name(data: &[u8]) -> Option<String> {
    Some(match *data {
        [6] => "tcp".into(),
        [17] => "udp".into(),
        [1] => "icmp".into(),
        [58] => "icmpv6".into(),
        [n] => n.to_string(),
        _ => return None,
    })
}

fn ct_state_names(bits: u32) -> String {
    let names: Vec<_> = [
        (1, "invalid"),
        (2, "established"),
        (4, "related"),
        (8, "new"),
    ]
    .into_iter()
    .filter_map(|(flag, label)| (bits & flag != 0).then_some(label))
    .collect();
    if names.is_empty() {
        format!("0x{bits:x}")
    } else {
        names.join(",")
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU16;

    use crate::policy::{self, HostPolicy, LanDatabase, Protocol, ServicePort};
    use crate::rules::{self, FirewallRule, Transport, Verdict};

    use super::*;

    #[test]
    fn formats_full_enforce_table_without_unknown_exprs() {
        let policy = HostPolicy {
            mode: policy::PolicyMode::Enforce,
            confined_process_ports: true,
            bus_port: None,
            ssh_ports: vec![22, 2222],
            wireguard_interface: Some("orbit".into()),
            wireguard_ports: vec![51820],
            protected_wireguard_ports: Vec::new(),
            incus_bridge: Some("orbitinst0".into()),
            bridge_input_ports: vec![1025, 3128, 8443],
            role_ports: vec![
                ServicePort {
                    label: "http".into(),
                    protocol: Protocol::Tcp,
                    port: 80,
                },
                ServicePort {
                    label: "https-quic".into(),
                    protocol: Protocol::Udp,
                    port: 443,
                },
            ],
            lan_databases: vec![LanDatabase {
                address: "10.20.30.40".parse().unwrap(),
                port: NonZeroU16::new(5432).unwrap(),
            }],
            lan_dns: vec!["192.168.6.10".parse().unwrap()],
            cluster_lan_allows: Vec::new(),
            isolates_peers: false,
            strict: None,
        };
        let op_rules = [
            FirewallRule {
                id: 7,
                action: Verdict::Allow,
                port: "8000:8100".into(),
                protocol: Transport::Tcp,
                source: "203.0.113.0/24".into(),
            },
            FirewallRule {
                id: 8,
                action: Verdict::Deny,
                port: "5432".into(),
                protocol: Transport::Any,
                source: "2001:db8::/64".into(),
            },
        ];
        let (input, forward) = rules::table_rules(&op_rules);
        let rs = policy::render_with_policy("orbit_firewall", &input, &forward, &policy).unwrap();
        let text = ruleset(&rs);

        assert!(
            !text.contains("Meta {")
                && !text.contains("Cmp {")
                && !text.contains("Payload {")
                && !text.contains("Ct {")
                && !text.contains("Bitwise {"),
            "formatter left raw debug exprs:\n{text}"
        );
        for expected in [
            "table inet orbit_firewall {",
            &format!("comment \"{}\"", rs.comment),
            "type filter hook input priority filter; policy drop;",
            "type filter hook forward priority filter - 1; policy drop;",
            "iifname \"lo\" counter accept comment \"floor:loopback\"",
            "ct state established,related counter accept comment \"floor:established\"",
            "ct state invalid counter drop comment \"floor:invalid\"",
            "icmp type destination-unreachable counter accept comment \"floor:icmp\"",
            "icmpv6 type mld2-listener-report counter accept comment \"floor:icmpv6\"",
            "meta nfproto ipv4 udp sport 67 udp dport 68 counter accept comment \"floor:dhcp\"",
            "ip6 saddr fe80::/10 udp sport 547 udp dport 546 counter accept comment \"floor:dhcpv6\"",
            "iifname != \"docker0\" iifname != \"br-*\" iifname != \"orbitinst0\" tcp dport 2222 counter accept comment \"floor:ssh\"",
            "udp dport 51820 counter accept comment \"floor:wireguard\"",
            "ip saddr 203.0.113.0/24 tcp dport 8000-8100 counter accept comment \"orbit:rule-7\"",
            "ip6 saddr 2001:db8::/64 tcp dport 5432 counter drop comment \"orbit:rule-8\"",
            "iifname \"docker0\" meta mark 0x4f524254 ct original ip daddr 10.0.0.0/8 counter accept comment \"floor:process-private\"",
            "meta nfproto ipv4 meta l4proto tcp iifname . ip saddr . ip daddr . tcp dport @grants counter accept comment \"floor:grant\"",
            "ip saddr 192.168.6.0/24 ip daddr 192.168.6.10 udp dport 53 counter accept comment \"floor:lan-dns\"",
            "iifname != \"docker0\" iifname != \"br-*\" ct status dnat ct protocol tcp ct original proto-dst 8000-8100 ct original ip saddr 203.0.113.0/24 counter accept comment \"orbit:rule-7\"",
            "oifname \"docker0\" ct status dnat ct protocol tcp ct original proto-dst 5432 ct original ip saddr 10.20.30.0/24 ct original ip daddr 10.20.30.40 counter accept comment \"floor:lan-database\"",
            "iifname != \"docker0\" iifname != \"br-*\" ct status dnat ct protocol udp ct original proto-dst 443 counter accept comment \"floor:role-dnat-https-quic\"",
        ] {
            assert!(
                text.contains(expected),
                "missing expected line:\n  {expected}\nin:\n{text}"
            );
        }
    }

    #[test]
    fn formats_coexist_table_with_accept_policy() {
        let op_rules = [FirewallRule {
            id: 1,
            action: Verdict::Deny,
            port: "5432".into(),
            protocol: Transport::Tcp,
            source: "any".into(),
        }];
        let (input, forward) = rules::table_rules(&op_rules);
        let rs = policy::render("orbit_firewall", &input, &forward).unwrap();
        let text = ruleset(&rs);
        assert!(text.contains("type filter hook input priority filter; policy accept;"));
        assert!(text.contains("type filter hook forward priority filter - 1; policy accept;"));
        assert!(text.contains("tcp dport 5432 counter drop comment \"orbit:rule-1\""));
    }
}
