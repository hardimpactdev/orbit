//! Translate only verified public input. The protected-port catalogue is an admission guard.
use std::{
    collections::{BTreeMap, BTreeSet},
    net::IpAddr,
    num::NonZeroU16,
};

use chrono::Utc;
use ipnet::IpNet;
use orbit_extension::{HostResult, Refusal};
use orbit_gateway_core::{
    AppState,
    access::WireGuardNetwork,
    converge,
    db::{
        self, Node,
        firewall::{self as rules, Rule, status},
    },
    firewall::{self, NodePorts},
    operations,
};
use orbit_proto::{
    firewall::{PolicyMode, Report},
    rpc::FirewallList,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::{Uuid, Variant, Version};

use crate::{
    invalid,
    provider::{Inventory, Policy, family},
    storage,
};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Profile {
    pub uuid: String,
    pub public_ip: IpAddr,
    mode: PolicyMode,
    ssh_via_tunnel: bool,
    wireguard: Tunnel,
    udp_returns: Vec<Reply>,
    web: Option<Web>,
    #[serde(default)]
    public_allow_ids: BTreeSet<i64>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Web {
    http: NonZeroU16,
    https: NonZeroU16,
    quic: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Tunnel {
    peer: IpAddr,
    peer_port: NonZeroU16,
    local_port: NonZeroU16,
    stable: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    source: IpAddr,
    source_port: NonZeroU16,
    local_start: NonZeroU16,
    local_end: NonZeroU16,
}

pub(super) fn public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => {
            !v.is_private()
                && !v.is_link_local()
                && !v.is_loopback()
                && !v.is_multicast()
                && !v.is_broadcast()
                && v.octets()[0] != 0
                && v.octets()[0] < 240
                && !(v.octets()[0] == 100 && (64..128).contains(&v.octets()[1]))
        }
        IpAddr::V6(v) => v.segments()[0] & 0xe000 == 0x2000,
    }
}

fn unsafe_plan() -> Refusal {
    Refusal::conflict(
        "upcloud.unsafe",
        "Verify public web and tunnel ports, UDP replies, operator scope and the 1000-rule limit.",
    )
}

fn host_error() -> Refusal {
    Refusal::conflict(
        "upcloud.host",
        "A fresh, consistent Linux firewall report matching the selected mode and Node settings is required.",
    )
}

impl Profile {
    pub(super) fn validate(&self) -> HostResult<()> {
        let id = Uuid::try_parse(&self.uuid).map_err(|_| invalid())?;
        if id.to_string() != self.uuid
            || id.get_version() != Some(Version::Random)
            || id.get_variant() != Variant::RFC4122
            || !public(self.public_ip)
        {
            return Err(invalid());
        }
        if !self.ssh_via_tunnel
            || !self.wireguard.stable
            || matches!(self.wireguard.local_port.get(), 68 | 546)
            || !public(self.wireguard.peer)
            || self.udp_returns.is_empty()
            || self.udp_returns.len() > 1000
            || self.udp_returns.iter().any(|r| {
                !public(r.source)
                    || r.local_start.get() < 1024
                    || r.local_end < r.local_start
                    || r.local_start == self.wireguard.local_port
                        && r.local_end == self.wireguard.local_port
            })
            || self.web.as_ref().is_some_and(|w| {
                w.http == w.https || w.quic && w.https == self.wireguard.local_port
            })
        {
            return Err(unsafe_plan());
        }
        Ok(())
    }
}

// SQLite can reuse a deleted firewall rule ID. Bind consent to the actual rule and creation time.
pub(super) type Approvals = BTreeMap<i64, String>;

pub(super) struct Scope {
    pub approvals: Approvals,
    pub pending: Vec<i64>,
}

pub(super) struct HostPolicy {
    pub node: Node,
    operators: Vec<(Rule, Option<IpNet>)>,
    web: Option<Web>,
    ssh: u16,
    tunnel: IpNet,
}

pub(super) async fn observe(name: &str, profile: &Profile) -> HostResult<HostPolicy> {
    let node = db::get_node(name)
        .await
        .map_err(storage)?
        .ok_or_else(|| Refusal::new(404, "not_found", "Node not found."))?;
    let state = laravel::resolve::<AppState>().await.map_err(storage)?;
    // The serving Gateway may be an agentless record without any roles. The
    // configured VPN hub can also outlive its role during a transition.
    let control = |role: &str| matches!(role, "vpn" | "gateway");
    let unsupported = || {
        Refusal::conflict(
            "upcloud.unsupported",
            "This profile cannot protect a Gateway, VPN hub or Node without an agent.",
        )
    };
    if !node.agent
        || state.serving_node.as_deref() == Some(name)
        || node.roles.iter().any(|r| control(&r.role))
        || db::vpn::settings()
            .await
            .map_err(storage)?
            .is_some_and(|vpn| vpn.hub_node.as_deref() == Some(name))
    {
        return Err(unsupported());
    }
    let observed = state
        .node_states
        .fresh(name, Utc::now())
        .ok_or_else(host_error)?;
    if observed.roles.keys().any(|role| control(role)) {
        return Err(unsupported());
    }
    let fw = observed.firewall.ok_or_else(host_error)?;
    if node.platform != "linux"
        || !state.presence.is_online(name)
        || !converge::is_fresh(observed.observed_at, Utc::now())
        || fw.mode != profile.mode
        || fw.detected_mode != Some(fw.mode)
        || fw.needs_reconcile()
        || observed.observed_at > Utc::now() + chrono::TimeDelta::seconds(30)
        || observed.role_settings.as_deref() != Some(&node.settings.digest())
        || node.roles.iter().any(|r| r.status != "active")
    {
        return Err(host_error());
    }
    let ports = NodePorts::for_node(
        &rules::node_add_input(name).await.map_err(storage)?,
        &node.settings,
    );
    let web_role = |s: &str| matches!(s, "app-dev" | "app-prod" | "ingress" | "websocket");
    let serves = node.roles.iter().any(|r| web_role(&r.role));
    if node
        .roles
        .iter()
        .filter(|r| web_role(&r.role))
        .any(|r| !observed.roles.contains_key(&r.role))
        || observed
            .roles
            .keys()
            .any(|name| web_role(name) && !node.roles.iter().any(|r| r.role == *name))
        || observed
            .roles
            .iter()
            .any(|(name, role)| web_role(name) && !role.in_sync())
    {
        return Err(host_error());
    }
    let web = match (fw.mode, serves, &profile.web) {
        (PolicyMode::Enforce, true, None) => Some(Web {
            http: NonZeroU16::new(ports.http).ok_or_else(unsafe_plan)?,
            https: NonZeroU16::new(ports.https).ok_or_else(unsafe_plan)?,
            quic: true,
        }),
        (PolicyMode::Coexist, true, Some(w))
            if w.http.get() == ports.http && w.https.get() == ports.https =>
        {
            Some(Web {
                http: w.http,
                https: w.https,
                quic: w.quic,
            })
        }
        (_, false, None) => None,
        _ => return Err(unsafe_plan()),
    };
    if web.as_ref().is_some_and(|w| {
        w.http == w.https
            || [w.http.get(), w.https.get()]
                .iter()
                .any(|p| [22, ports.ssh].contains(p))
            || w.quic && w.https == profile.wireguard.local_port
    }) {
        return Err(unsafe_plan());
    }
    let report = operations::call(&state, name, &FirewallList {})
        .await
        .map_err(|_| host_error())?;
    if fw.mode == PolicyMode::Enforce && !report.present {
        return Err(host_error());
    }
    let operators = verified_rules(rules::list(Some(name)).await.map_err(storage)?, &report)?;
    let tunnel: IpNet = WireGuardNetwork::configured()
        .cidr()
        .parse()
        .map_err(|_| unsafe_plan())?;
    Ok(HostPolicy {
        node,
        operators: public_operators(operators, tunnel)?,
        web,
        ssh: ports.ssh,
        tunnel,
    })
}

fn verified_rules(mut entries: Vec<Rule>, report: &Report) -> HostResult<Vec<Rule>> {
    entries.retain(|r| r.status != status::FAILED);
    if !report.in_sync
        || !entries.is_empty() && !report.present
        || entries.iter().any(|r| {
            r.status != status::ACTIVE || firewall::drift(r, report) != rules::drift::IN_SYNC
        })
        || report.live.iter().any(|l| {
            l.direction == "in"
                && (l.in_interface.is_some()
                    || l.out_interface.is_some()
                    || l.destination != "any"
                    || l.source_port != "any"
                    || l.family.as_deref().is_some_and(|family| {
                        let Ok(address) = l
                            .source
                            .split('/')
                            .next()
                            .unwrap_or_default()
                            .parse::<IpAddr>()
                        else {
                            return true;
                        };
                        family != if address.is_ipv4() { "v4" } else { "v6" }
                    })
                    || !entries
                        .iter()
                        .any(|r| l.comment == format!("orbit:rule-{}", r.id)))
        })
    {
        return Err(host_error());
    }
    Ok(firewall::ordered(entries))
}

// Keep family-specific zero prefixes distinct from "any". Do not infer a public
// exception from a prefix spanning both external and internal networks.
fn public_operators(entries: Vec<Rule>, tunnel: IpNet) -> HostResult<Vec<(Rule, Option<IpNet>)>> {
    let mut scoped = Vec::new();
    for row in entries {
        if row.source == "any" {
            scoped.push((row, None));
            continue;
        }
        let net = row
            .source
            .parse::<IpNet>()
            .or_else(|_| row.source.parse::<IpAddr>().map(IpNet::from))
            .map_err(|_| unsafe_plan())?;
        if net.prefix_len() != 0 {
            if tunnel.contains(&net)
                || !public(net.network()) && !public(net.broadcast()) && net.prefix_len() >= 7
            {
                continue;
            }
            if !public(net.network())
                || !public(net.broadcast())
                || net.contains(&tunnel)
                || [
                    "10.0.0.0",
                    "100.64.0.0",
                    "127.0.0.0",
                    "169.254.0.0",
                    "172.16.0.0",
                    "192.168.0.0",
                ]
                .iter()
                .any(|ip| net.contains(&ip.parse::<IpAddr>().expect("reserved IPv4 address")))
            {
                return Err(unsafe_plan());
            }
        }
        scoped.push((row, Some(net)));
    }
    Ok(scoped)
}

fn inbound(family: &str, protocol: &str, action: &str) -> Value {
    let mut rule = json!({"direction":"in","action":action,"family":family});
    if !protocol.is_empty() {
        rule["protocol"] = json!(protocol);
    }
    rule
}

fn ports(rule: &mut Value, start: u16, end: u16) {
    rule["destination_port_start"] = json!(start.to_string());
    rule["destination_port_end"] = json!(end.to_string());
}

fn reply(ip: IpAddr, remote: u16, start: u16, end: u16) -> Value {
    let mut rule = inbound(family(ip), "udp", "accept");
    rule["source_address_start"] = json!(ip);
    rule["source_address_end"] = json!(ip);
    rule["source_port_start"] = json!(remote.to_string());
    rule["source_port_end"] = json!(remote.to_string());
    ports(&mut rule, start, end);
    rule
}

impl HostPolicy {
    pub(super) fn scope(
        &self,
        profile: &Profile,
        approved: Option<&Approvals>,
    ) -> HostResult<Scope> {
        let mut approvals = Approvals::new();
        let mut pending = Vec::new();
        for (row, source) in &self.operators {
            if row.action != "allow"
                || profile.mode == PolicyMode::Enforce
                    && source.is_some_and(|net| net.prefix_len() != 0)
            {
                continue;
            }
            let key = json!([row.created_at, row.source, row.protocol, row.port]).to_string();
            let confirmed = approved.map_or_else(
                || profile.public_allow_ids.contains(&row.id),
                |a| a.get(&row.id) == Some(&key),
            );
            if confirmed {
                approvals.insert(row.id, key);
            } else {
                pending.push(row.id);
            }
        }
        if approved.is_none() && approvals.len() != profile.public_allow_ids.len() {
            return Err(unsafe_plan());
        }
        Ok(Scope { approvals, pending })
    }

    fn operator(
        &self,
        row: &Rule,
        source: Option<IpNet>,
        profile: &Profile,
        families: &BTreeSet<&str>,
        chain: &mut Vec<Value>,
    ) -> HostResult<()> {
        let (first, last) = row.port.split_once(':').unwrap_or((&row.port, &row.port));
        let first = first.parse::<u16>().map_err(|_| unsafe_plan())?;
        let last = last.parse::<u16>().map_err(|_| unsafe_plan())?;
        let protocols: &[&str] = match row.protocol.as_str() {
            "tcp" => &["tcp"],
            "udp" => &["udp"],
            "any" => &["tcp", "udp"],
            _ => return Err(unsafe_plan()),
        };
        let range = first..=last;
        let action = match row.action.as_str() {
            "allow" => {
                if protocols.contains(&"tcp") && (range.contains(&self.ssh) || range.contains(&22))
                    || protocols.contains(&"udp")
                        && range.contains(&profile.wireguard.local_port.get())
                {
                    return Err(unsafe_plan());
                }
                "accept"
            }
            "deny" => {
                if protocols.contains(&"udp")
                    && range.contains(&profile.wireguard.local_port.get())
                    && source.is_none_or(|net| net.contains(&profile.wireguard.peer))
                {
                    return Err(unsafe_plan());
                }
                "drop"
            }
            _ => return Err(unsafe_plan()),
        };
        for &family_name in families {
            if source.is_some_and(|net| family(net.addr()) != family_name) {
                continue;
            }
            for &protocol in protocols {
                let mut rule = inbound(family_name, protocol, action);
                if let Some(net) = source {
                    rule["source_address_start"] = json!(net.network());
                    rule["source_address_end"] = json!(net.broadcast());
                }
                ports(&mut rule, first, last);
                chain.push(rule);
            }
        }
        Ok(())
    }

    pub(super) fn compile(
        &self,
        profile: &Profile,
        inventory: &Inventory,
        scope: &Scope,
    ) -> HostResult<Policy> {
        profile.validate()?;
        let mut chain = Vec::new();
        let families: BTreeSet<_> = inventory.public.iter().copied().map(family).collect();
        let wg = &profile.wireguard;
        if !families.contains(family(wg.peer)) || self.tunnel.contains(&wg.peer) {
            return Err(unsafe_plan());
        }
        // Preserve Utility only at the server's own Utility addresses.
        for &ip in &inventory.utility {
            let mut rule = inbound(family(ip), "", "accept");
            rule["destination_address_start"] = json!(ip);
            rule["destination_address_end"] = json!(ip);
            chain.push(rule);
        }
        for &name in &families {
            chain.push(inbound(name, "icmp", "accept"));
            let (remote, local) = if name == "IPv4" {
                ("67", 68)
            } else {
                ("547", 546)
            };
            let mut dhcp = inbound(name, "udp", "accept");
            dhcp["source_port_start"] = json!(remote);
            dhcp["source_port_end"] = json!(remote);
            if name == "IPv6" {
                dhcp["source_address_start"] = json!("fe80::");
                dhcp["source_address_end"] = json!("febf:ffff:ffff:ffff:ffff:ffff:ffff:ffff");
            }
            ports(&mut dhcp, local, local);
            chain.push(dhcp);
        }
        chain.push(reply(
            wg.peer,
            wg.peer_port.get(),
            wg.local_port.get(),
            wg.local_port.get(),
        ));
        for r in &profile.udp_returns {
            if !families.contains(family(r.source)) || self.tunnel.contains(&r.source) {
                return Err(unsafe_plan());
            }
            // Ephemeral UDP ranges often straddle the local tunnel port. Keep that
            // socket reachable exclusively through the reviewed peer tuple.
            let (start, end, local) = (r.local_start.get(), r.local_end.get(), wg.local_port.get());
            let mut allow = |a, b| chain.push(reply(r.source, r.source_port.get(), a, b));
            if (start..=end).contains(&local) {
                if start < local {
                    allow(start, local - 1);
                }
                if local < end {
                    allow(local + 1, end);
                }
            } else {
                allow(start, end);
            }
        }
        for (row, source) in &self.operators {
            if !scope.pending.contains(&row.id) {
                self.operator(row, *source, profile, &families, &mut chain)?;
            }
            if chain.len() > 1000 {
                return Err(unsafe_plan());
            }
        }
        if let Some(web) = &self.web {
            for &name in &families {
                for (proto, port) in [("tcp", web.http), ("tcp", web.https), ("udp", web.https)] {
                    if proto == "udp" && !web.quic {
                        continue;
                    }
                    let mut rule = inbound(name, proto, "accept");
                    ports(&mut rule, port.get(), port.get());
                    chain.push(rule);
                }
            }
        }
        // Both terminal actions must already be safe under the server's previous defaults.
        chain.push(json!({"direction":"in","action":"drop"}));
        chain.push(json!({"direction":"out","action":"accept"}));
        if chain.len() > 1000 {
            return Err(unsafe_plan());
        }
        Ok(Policy::desired(chain))
    }
}
