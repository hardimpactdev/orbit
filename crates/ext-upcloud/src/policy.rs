//! Translate only verified public input. The protected-port catalogue is an admission guard.
use std::{
    collections::{BTreeMap, BTreeSet},
    net::{IpAddr, SocketAddr},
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum PublicExposure {
    None,
    Ingress,
    DirectRoutes,
}

/// Whether an existing selection approved opening public web ports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WebApproval {
    /// Preview, unconsumed selection, or pre-migration row.
    Unrecorded,
    /// Approved with no public web ports; refuses silent broadening.
    Private,
    /// Approved with public web ports.
    Public,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Profile {
    pub uuid: String,
    pub public_ip: IpAddr,
    mode: PolicyMode,
    ssh_via_tunnel: bool,
    udp_returns: Vec<Reply>,
    web: Option<Web>,
    #[serde(default)]
    public_allow_ids: BTreeSet<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Web {
    http: NonZeroU16,
    https: NonZeroU16,
    quic: bool,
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
            || self.udp_returns.is_empty()
            || self.udp_returns.len() > 1000
            || self.udp_returns.iter().any(|r| {
                !public(r.source) || r.local_start.get() < 1024 || r.local_end < r.local_start
            })
            || self.web.as_ref().is_some_and(|w| w.http == w.https)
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
    pub hub: SocketAddr,
    pub exposure: PublicExposure,
    operators: Vec<(Rule, Option<IpNet>)>,
    web: Option<Web>,
    ssh: u16,
    tunnel: IpNet,
}

impl HostPolicy {
    pub(super) fn web_approval(&self) -> WebApproval {
        if self.web.is_some() {
            WebApproval::Public
        } else {
            WebApproval::Private
        }
    }
}

pub(super) fn vpn_error() -> Refusal {
    Refusal::conflict(
        "upcloud.vpn",
        "Verify the active VPN hub, public IP endpoint, matching listen port and converged peer configuration.",
    )
}

pub(super) async fn endpoint(raw: Option<&str>, port: u16) -> HostResult<SocketAddr> {
    let socket = if let Some(raw) = raw {
        raw.parse::<SocketAddr>().map_err(|_| vpn_error())?
    } else {
        let name = db::vpn::active_hub()
            .await
            .map_err(storage)?
            .ok_or_else(vpn_error)?;
        let hub = db::get_node(&name)
            .await
            .map_err(storage)?
            .ok_or_else(vpn_error)?;
        SocketAddr::new(hub.host.parse().map_err(|_| vpn_error())?, port)
    };
    if port == 0
        || socket.port() != port
        || !public(socket.ip())
        || matches!(socket, SocketAddr::V6(v6) if v6.scope_id() != 0)
    {
        return Err(vpn_error());
    }
    Ok(socket)
}

async fn peer_endpoint(
    node: &Node,
    observed: Option<&orbit_proto::state::WireGuardPeerState>,
) -> HostResult<SocketAddr> {
    use orbit_gateway_core::api::canonical_wireguard_key;
    use orbit_gateway_nodes::vpn;
    let settings = db::vpn::settings()
        .await
        .map_err(storage)?
        .ok_or_else(vpn_error)?;
    let address = settings
        .address
        .parse::<vpn::HubAddress>()
        .map_err(|()| vpn_error())?;
    let hubs = db::node_settings::role_holders("vpn")
        .await
        .map_err(storage)?;
    let [(name, status)] = hubs.as_slice() else {
        return Err(vpn_error());
    };
    let hub = db::get_node(name)
        .await
        .map_err(storage)?
        .ok_or_else(vpn_error)?;
    let peer = observed.ok_or_else(vpn_error)?;
    if status != "active"
        || !hub.agent
        || !vpn::address_matches_network(address)
        || hub.wireguard_ip.as_deref() != Some(&address.address.to_string())
        || !hub
            .wireguard_public_key
            .as_deref()
            .is_some_and(canonical_wireguard_key)
        || node.wireguard_public_key.as_deref() != Some(&peer.public_key)
        || !canonical_wireguard_key(&peer.public_key)
    {
        return Err(vpn_error());
    }
    // Use the exact input the Gateway issues. This checks hub_node, convergence,
    // the peer address, hub public key, and Orbit's endpoint fallback together.
    let input = vpn::bootstrap_peer_input(&node.name)
        .await
        .map_err(|_| vpn_error())?
        .ok_or_else(vpn_error)?;
    let socket = endpoint(settings.endpoint.as_deref(), settings.listen_port).await?;
    if input["hub"]["endpoint"]
        .as_str()
        .and_then(|s| s.parse().ok())
        != Some(socket)
        || orbit_proto::state::wireguard_peer_input_digest(&input).map_err(|_| vpn_error())?
            != peer.input_digest
    {
        return Err(vpn_error());
    }
    Ok(socket)
}

pub(super) fn resolve_web(
    mode: PolicyMode,
    exposure: PublicExposure,
    ports: NodePorts,
    profile_web: Option<&Web>,
    approved: WebApproval,
) -> HostResult<Option<Web>> {
    let web = match (mode, exposure, profile_web) {
        (PolicyMode::Enforce, PublicExposure::Ingress, None) => Some(Web {
            http: NonZeroU16::new(ports.http).ok_or_else(unsafe_plan)?,
            https: NonZeroU16::new(ports.https).ok_or_else(unsafe_plan)?,
            quic: true,
        }),
        (
            PolicyMode::Coexist | PolicyMode::Enforce,
            PublicExposure::Ingress | PublicExposure::DirectRoutes,
            Some(w),
        ) if w.http.get() == ports.http && w.https.get() == ports.https => Some(*w),
        (_, PublicExposure::None, None) => None,
        _ => return Err(unsafe_plan()),
    };
    if web.is_some() && approved == WebApproval::Private {
        return Err(unsafe_plan());
    }
    if web.as_ref().is_some_and(|w| {
        w.http == w.https
            || [w.http.get(), w.https.get()]
                .iter()
                .any(|p| [22, ports.ssh].contains(p))
    }) {
        return Err(unsafe_plan());
    }
    Ok(web)
}

async fn observe_exposure(
    name: &str,
    node: &Node,
    observed: &orbit_proto::state::NodeState,
) -> HostResult<PublicExposure> {
    let caddy_role = |s: &str| matches!(s, "app-dev" | "app-prod" | "ingress" | "websocket");
    let has_caddy = node.roles.iter().any(|r| caddy_role(&r.role));
    let has_ingress = node.roles.iter().any(|r| r.role == "ingress");
    if node
        .roles
        .iter()
        .filter(|r| caddy_role(&r.role))
        .any(|r| !observed.roles.contains_key(&r.role))
        || observed
            .roles
            .keys()
            .any(|role| caddy_role(role) && !node.roles.iter().any(|r| r.role == *role))
        || observed
            .roles
            .iter()
            .any(|(role, state)| caddy_role(role) && !state.in_sync())
    {
        return Err(host_error());
    }
    let ingress_relocating = db::routes::ingress_leaving(name).await.map_err(storage)?
        || !db::routes::staged_ingress_routes(name)
            .await
            .map_err(storage)?
            .is_empty();
    if ingress_relocating {
        return Err(host_error());
    }
    if has_ingress {
        return Ok(PublicExposure::Ingress);
    }
    let node_routes = db::routes::on_node(name).await.map_err(storage)?;
    let public_route_in_flight = node_routes
        .iter()
        .any(|r| r.publication == "public" && matches!(r.status.as_str(), "pending" | "removing"))
        || db::routes::public_operation_running(name)
            .await
            .map_err(storage)?;
    if public_route_in_flight {
        return Err(host_error());
    }
    if node_routes
        .iter()
        .any(|r| r.publication == "public" && r.status == "active")
    {
        if !has_caddy {
            return Err(host_error());
        }
        return Ok(PublicExposure::DirectRoutes);
    }
    Ok(PublicExposure::None)
}

pub(super) async fn observe(
    name: &str,
    profile: &Profile,
    approved: WebApproval,
) -> HostResult<HostPolicy> {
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
    let hub = peer_endpoint(&node, observed.wireguard_peer.as_ref()).await?;
    let ports = NodePorts::for_node(
        &rules::node_add_input(name).await.map_err(storage)?,
        &node.settings,
    );
    let exposure = observe_exposure(name, &node, &observed).await?;
    let web = resolve_web(fw.mode, exposure, ports, profile.web.as_ref(), approved)?;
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
        hub,
        exposure,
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

fn from_udp(ip: IpAddr, remote: u16) -> Value {
    let mut rule = inbound(family(ip), "udp", "accept");
    rule["source_address_start"] = json!(ip);
    rule["source_address_end"] = json!(ip);
    rule["source_port_start"] = json!(remote.to_string());
    rule["source_port_end"] = json!(remote.to_string());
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
                {
                    return Err(unsafe_plan());
                }
                "accept"
            }
            "deny" => "drop",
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
        staged: Option<SocketAddr>,
    ) -> HostResult<Policy> {
        profile.validate()?;
        let mut chain = Vec::new();
        let families: BTreeSet<_> = inventory.public.iter().copied().map(family).collect();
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
        // A spoke has no ListenPort. The verified hub tuple must precede
        // operator drops and work for any port chosen at boot by the kernel.
        for hub in std::iter::once(self.hub).chain(staged.filter(|s| *s != self.hub)) {
            if !families.contains(family(hub.ip()))
                || self.tunnel.contains(&hub.ip())
                || inventory.public.contains(&hub.ip())
            {
                return Err(vpn_error());
            }
            chain.push(from_udp(hub.ip(), hub.port()));
        }
        for r in &profile.udp_returns {
            if !families.contains(family(r.source)) || self.tunnel.contains(&r.source) {
                return Err(unsafe_plan());
            }
            let mut rule = from_udp(r.source, r.source_port.get());
            ports(&mut rule, r.local_start.get(), r.local_end.get());
            chain.push(rule);
        }
        for (row, source) in &self.operators {
            if !scope.pending.contains(&row.id) {
                self.operator(row, *source, &families, &mut chain)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn ports(http: u16, https: u16) -> NodePorts {
        NodePorts {
            http,
            https,
            ..NodePorts::default()
        }
    }

    fn web_tcp(http: u16, https: u16) -> Web {
        Web {
            http: NonZeroU16::new(http).expect("non-zero HTTP port"),
            https: NonZeroU16::new(https).expect("non-zero HTTPS port"),
            quic: false,
        }
    }

    fn web_quic(http: u16, https: u16) -> Web {
        Web {
            http: NonZeroU16::new(http).expect("non-zero HTTP port"),
            https: NonZeroU16::new(https).expect("non-zero HTTPS port"),
            quic: true,
        }
    }

    #[test]
    fn private_exposure_omits_web_ports_and_refuses_explicit_web_overrides() {
        for (mode, p) in [
            (PolicyMode::Enforce, ports(8480, 8443)),
            (PolicyMode::Enforce, ports(8480, 9443)),
            (PolicyMode::Coexist, ports(8480, 8443)),
        ] {
            for approval in [
                WebApproval::Unrecorded,
                WebApproval::Private,
                WebApproval::Public,
            ] {
                assert_eq!(
                    resolve_web(mode, PublicExposure::None, p, None, approval).unwrap(),
                    None,
                    "mode={mode:?} ports={p:?} approval={approval:?}"
                );
            }
            let override_web = web_tcp(p.http, p.https);
            let err = resolve_web(
                mode,
                PublicExposure::None,
                p,
                Some(&override_web),
                WebApproval::Unrecorded,
            )
            .unwrap_err();
            assert_eq!(err.code, "upcloud.unsafe");
        }
    }

    #[test]
    fn ingress_preserves_coexist_and_enforce_and_blocks_private_broadening() {
        let p = ports(80, 443);
        let coexist_web = web_tcp(80, 443);
        assert_eq!(
            resolve_web(
                PolicyMode::Coexist,
                PublicExposure::Ingress,
                p,
                Some(&coexist_web),
                WebApproval::Unrecorded,
            )
            .unwrap(),
            Some(coexist_web)
        );
        assert_eq!(
            resolve_web(
                PolicyMode::Coexist,
                PublicExposure::Ingress,
                p,
                None,
                WebApproval::Unrecorded,
            )
            .unwrap_err()
            .code,
            "upcloud.unsafe"
        );
        assert_eq!(
            resolve_web(
                PolicyMode::Enforce,
                PublicExposure::Ingress,
                p,
                None,
                WebApproval::Unrecorded,
            )
            .unwrap(),
            Some(web_quic(80, 443))
        );
        assert_eq!(
            resolve_web(
                PolicyMode::Enforce,
                PublicExposure::Ingress,
                p,
                Some(&coexist_web),
                WebApproval::Public,
            )
            .unwrap(),
            Some(coexist_web)
        );
        // Previously private selection must refuse silent broadening when ingress is added.
        assert_eq!(
            resolve_web(
                PolicyMode::Enforce,
                PublicExposure::Ingress,
                p,
                None,
                WebApproval::Private,
            )
            .unwrap_err()
            .code,
            "upcloud.unsafe"
        );
        // Mismatched ports and SSH collisions fail closed.
        let wrong_ports = web_tcp(8480, 8443);
        assert_eq!(
            resolve_web(
                PolicyMode::Coexist,
                PublicExposure::Ingress,
                p,
                Some(&wrong_ports),
                WebApproval::Unrecorded,
            )
            .unwrap_err()
            .code,
            "upcloud.unsafe"
        );
        let ssh_collision = NodePorts {
            ssh: 2222,
            http: 2222,
            https: 443,
            ..NodePorts::default()
        };
        assert_eq!(
            resolve_web(
                PolicyMode::Enforce,
                PublicExposure::Ingress,
                ssh_collision,
                None,
                WebApproval::Unrecorded,
            )
            .unwrap_err()
            .code,
            "upcloud.unsafe"
        );
    }

    #[test]
    fn direct_public_routes_require_explicit_web_approval_and_never_auto_open() {
        let p = ports(80, 443);
        let explicit = web_tcp(80, 443);
        for mode in [PolicyMode::Enforce, PolicyMode::Coexist] {
            assert_eq!(
                resolve_web(
                    mode,
                    PublicExposure::DirectRoutes,
                    p,
                    None,
                    WebApproval::Unrecorded,
                )
                .unwrap_err()
                .code,
                "upcloud.unsafe"
            );
            assert_eq!(
                resolve_web(
                    mode,
                    PublicExposure::DirectRoutes,
                    p,
                    Some(&explicit),
                    WebApproval::Unrecorded,
                )
                .unwrap(),
                Some(explicit)
            );
            assert_eq!(
                resolve_web(
                    mode,
                    PublicExposure::DirectRoutes,
                    p,
                    Some(&explicit),
                    WebApproval::Private,
                )
                .unwrap_err()
                .code,
                "upcloud.unsafe"
            );
        }
    }
}
