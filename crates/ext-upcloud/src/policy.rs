//! Translate only verified public input. The protected-port catalogue is an admission guard.
use std::{
    collections::{BTreeMap, BTreeSet},
    net::{IpAddr, SocketAddr},
    num::NonZeroU16,
};

use chrono::Utc;
use ipnet::IpNet;
use orbit_extension::{HostResult, Refusal};
use orbit_hub_core::{
    AppState,
    access::WireGuardNetwork,
    db::{
        self, Node,
        firewall::{self as rules, Rule, status},
    },
    firewall::{self, NodePorts},
    operations,
    validation::domain::PUBLIC_ROLES,
};
use orbit_proto::{
    firewall::{PolicyMode, Report},
    rpc::FirewallList,
    state::{DnsObservation, TimeObservation, TimeSourceKind, is_public_ip},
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

/// Recorded public-web approval for an owned selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StoredWebApproval {
    /// Pre-existing selection with no recorded web approval (`public_web IS NULL`).
    Legacy,
    /// Approved with no public web ports (`public_web = 0`); refuses silent broadening.
    Private,
    /// Approved for `PublicExposure::Ingress` (`public_web = 1`).
    Ingress,
    /// Approved for `PublicExposure::DirectRoutes` with explicit `web` (`public_web = 2`).
    DirectRoutes,
    /// Migrated pre-existing `enforce` selection without `web` serving settled `DirectRoutes` (`public_web = 3`).
    LegacyEnforceDirect,
}

impl StoredWebApproval {
    pub(super) fn from_db(raw: Option<i64>) -> laravel::Result<Self> {
        match raw {
            None => Ok(Self::Legacy),
            Some(0) => Ok(Self::Private),
            Some(1) => Ok(Self::Ingress),
            Some(2) => Ok(Self::DirectRoutes),
            Some(3) => Ok(Self::LegacyEnforceDirect),
            Some(_) => Err(laravel::Error::msg("invalid UpCloud public_web flag")),
        }
    }

    pub(super) fn to_db(self) -> Option<i64> {
        match self {
            Self::Legacy => None,
            Self::Private => Some(0),
            Self::Ingress => Some(1),
            Self::DirectRoutes => Some(2),
            Self::LegacyEnforceDirect => Some(3),
        }
    }
}

/// Caller context for web policy resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WebContext {
    /// Fresh preview or unconsumed selection confirmation (no prior ownership).
    New,
    /// Owned stored selection during reconciliation, apply verification, or VPN staging.
    Stored(StoredWebApproval),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ResolvedWeb {
    pub web: Option<Web>,
    pub approval: StoredWebApproval,
}

#[derive(Clone, Serialize, Deserialize)]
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

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    source: IpAddr,
    source_port: NonZeroU16,
    local_start: NonZeroU16,
    local_end: NonZeroU16,
}

pub(super) fn public(ip: IpAddr) -> bool {
    is_public_ip(ip)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum CoverageStatus {
    Covered,
    Incomplete,
    Uncovered,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct CoverageGap {
    pub kind: &'static str,
    pub service: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_start: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_end: Option<u16>,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct UdpReturnCoverage {
    pub status: CoverageStatus,
    pub gaps: Vec<CoverageGap>,
}

impl UdpReturnCoverage {
    pub(super) fn refusal(&self) -> Refusal {
        let message = match self.status {
            CoverageStatus::Incomplete => {
                "Fresh Linux DNS and time upstream observations are required to validate udp_returns before selecting UpCloud firewall management."
            }
            CoverageStatus::Uncovered | CoverageStatus::Covered => {
                "Explicit udp_returns do not safely cover the Node's observed public DNS and time upstreams and local UDP ports."
            }
        };
        Refusal::conflict("upcloud.unsafe", message)
            .with_details(json!({"udp_return_coverage": self}))
    }
}

fn udp_returns_cover(
    returns: &[Reply],
    ip: IpAddr,
    source_port: u16,
    local_start: u16,
    local_end: u16,
) -> bool {
    let mut intervals: Vec<(u16, u16)> = returns
        .iter()
        .filter(|r| r.source == ip && r.source_port.get() == source_port)
        .map(|r| (r.local_start.get(), r.local_end.get()))
        .collect();
    intervals.sort_unstable();
    let mut next_needed = u32::from(local_start);
    let target = u32::from(local_end);
    for (start, end) in intervals {
        if u32::from(start) > next_needed {
            break;
        }
        next_needed = next_needed.max(u32::from(end) + 1);
        if next_needed > target {
            return true;
        }
    }
    next_needed > target
}

fn missing_gap(service: &'static str, detail: impl Into<String>) -> CoverageGap {
    CoverageGap {
        kind: "missing_evidence",
        service,
        address: None,
        source_port: None,
        local_start: None,
        local_end: None,
        detail: detail.into(),
    }
}

fn check_endpoint_coverage(
    returns: &[Reply],
    service: &'static str,
    ip: IpAddr,
    source_port: u16,
    local_start: u16,
    local_end: u16,
    gaps: &mut Vec<CoverageGap>,
) {
    if udp_returns_cover(returns, ip, source_port, local_start, local_end) {
        return;
    }
    let has_ip_and_port = returns
        .iter()
        .any(|r| r.source == ip && r.source_port.get() == source_port);
    let has_ip = returns.iter().any(|r| r.source == ip);
    let (kind, detail) = if has_ip_and_port {
        (
            "uncovered_local_port_range",
            format!(
                "udp_returns for {ip} UDP source port {source_port} do not cover local UDP ports {local_start}-{local_end}."
            ),
        )
    } else if has_ip {
        (
            "uncovered_source_port",
            format!(
                "udp_returns include {ip} but do not cover remote UDP source port {source_port} for local ports {local_start}-{local_end}."
            ),
        )
    } else {
        (
            "uncovered_upstream",
            format!(
                "Observed public {service} upstream {ip} (UDP {source_port} -> local {local_start}-{local_end}) is missing from udp_returns."
            ),
        )
    };
    gaps.push(CoverageGap {
        kind,
        service,
        address: Some(ip.to_string()),
        source_port: Some(source_port),
        local_start: Some(local_start),
        local_end: Some(local_end),
        detail,
    });
}

fn valid_port_range(start: Option<u16>, end: Option<u16>) -> Option<(u16, u16)> {
    let (s, e) = (start?, end?);
    (s > 0 && s <= e).then_some((s, e))
}

/// Evaluates whether explicit `profile.udp_returns` safely cover the Node's observed public DNS
/// and time upstreams and local UDP source port ranges. Never mutates or broadens `profile`.
pub(super) fn evaluate_udp_return_coverage(
    profile: &Profile,
    time: Option<&TimeObservation>,
    dns: Option<&DnsObservation>,
    families: Option<&BTreeSet<&str>>,
) -> UdpReturnCoverage {
    let mut gaps = Vec::new();
    let mut has_incomplete = false;
    let mut has_uncovered = false;

    let family_matches = |ip: IpAddr| families.is_none_or(|set| set.contains(family(ip)));

    // 1. Validate DNS upstreams.
    match dns {
        None => {
            has_incomplete = true;
            gaps.push(missing_gap(
                "dns",
                "Node state has no DNS upstream observation; upgrade orbit-agent or wait for a fresh Linux state report.",
            ));
        }
        Some(dns) => match dns.public_upstreams.as_deref() {
            None => {
                has_incomplete = true;
                gaps.push(missing_gap(
                    "dns",
                    "Node DNS upstream evidence is unavailable or inconclusive.",
                ));
            }
            Some(upstreams) => {
                let mut required = Vec::new();
                for ep in upstreams {
                    let Ok(ip) = ep.address.parse::<IpAddr>() else {
                        has_incomplete = true;
                        gaps.push(missing_gap(
                            "dns",
                            format!(
                                "Observed DNS upstream address {:?} is not a valid IP literal.",
                                ep.address
                            ),
                        ));
                        continue;
                    };
                    if ep.port == 0 {
                        has_incomplete = true;
                        gaps.push(missing_gap(
                            "dns",
                            format!("Observed DNS upstream {ip} reported invalid port 0."),
                        ));
                        continue;
                    }
                    if is_public_ip(ip) && family_matches(ip) {
                        required.push((ip, ep.port));
                    }
                }
                if !required.is_empty() {
                    if let Some((local_start, local_end)) =
                        valid_port_range(dns.local_port_start, dns.local_port_end)
                    {
                        let before = gaps.len();
                        for (ip, port) in required {
                            check_endpoint_coverage(
                                &profile.udp_returns,
                                "dns",
                                ip,
                                port,
                                local_start,
                                local_end,
                                &mut gaps,
                            );
                        }
                        if gaps.len() > before {
                            has_uncovered = true;
                        }
                    } else {
                        has_incomplete = true;
                        gaps.push(missing_gap(
                            "dns",
                            "Node local UDP ephemeral port range for DNS is unavailable.",
                        ));
                    }
                }
            }
        },
    }

    // 2. Validate time synchronization sources.
    match time {
        None => {
            has_incomplete = true;
            gaps.push(missing_gap(
                "time",
                "Node state has no time synchronization observation; upgrade orbit-agent or wait for a fresh Linux state report.",
            ));
        }
        Some(time) => match time.service.as_deref() {
            Some("host") => {}
            None => {
                has_incomplete = true;
                gaps.push(missing_gap(
                    "time",
                    "Node time synchronization service could not be determined.",
                ));
            }
            Some("none") => {
                has_uncovered = true;
                gaps.push(CoverageGap {
                    kind: "time_service_inactive",
                    service: "time",
                    address: None,
                    source_port: None,
                    local_start: None,
                    local_end: None,
                    detail: "No active time synchronization service is running on this Node."
                        .into(),
                });
            }
            Some(_) => {
                match time.source_kind {
                    None => {
                        has_incomplete = true;
                        gaps.push(missing_gap(
                            "time",
                            "Node time source configuration could not be verified as fixed or rotating.",
                        ));
                    }
                    Some(TimeSourceKind::Rotating | TimeSourceKind::Mixed) => {
                        has_uncovered = true;
                        gaps.push(CoverageGap {
                            kind: "rotating_time_sources",
                            service: "time",
                            address: None,
                            source_port: None,
                            local_start: None,
                            local_end: None,
                            detail: "Node time service uses rotating pool or hostname NTP sources that cannot be reliably pinned in a stateless firewall; configure fixed numeric NTP server IPs on the host first.".into(),
                        });
                    }
                    Some(TimeSourceKind::Fixed | TimeSourceKind::Local) => {}
                }

                let expect_public = matches!(time.source_kind, Some(TimeSourceKind::Fixed));
                match time.public_sources.as_deref() {
                    None => {
                        if !matches!(time.source_kind, Some(TimeSourceKind::Local)) {
                            has_incomplete = true;
                            gaps.push(missing_gap(
                                "time",
                                "Active NTP source addresses could not be read from the host time service.",
                            ));
                        }
                    }
                    Some(sources) => {
                        let mut required = Vec::new();
                        for ep in sources {
                            let Ok(ip) = ep.address.parse::<IpAddr>() else {
                                has_incomplete = true;
                                gaps.push(missing_gap(
                                    "time",
                                    format!("Observed NTP source address {:?} is not a valid IP literal.", ep.address),
                                ));
                                continue;
                            };
                            if ep.port == 0 {
                                has_incomplete = true;
                                gaps.push(missing_gap(
                                    "time",
                                    format!("Observed NTP source {ip} reported invalid port 0."),
                                ));
                                continue;
                            }
                            if is_public_ip(ip) && family_matches(ip) {
                                required.push((ip, ep.port));
                            }
                        }
                        if required.is_empty() && expect_public && sources.is_empty() {
                            has_incomplete = true;
                            gaps.push(missing_gap(
                                "time",
                                "No active public NTP sources are currently reported by the host time service.",
                            ));
                        } else if !required.is_empty() {
                            if let Some((local_start, local_end)) =
                                valid_port_range(time.local_port_start, time.local_port_end)
                            {
                                let before = gaps.len();
                                for (ip, port) in required {
                                    check_endpoint_coverage(
                                        &profile.udp_returns,
                                        "time",
                                        ip,
                                        port,
                                        local_start,
                                        local_end,
                                        &mut gaps,
                                    );
                                }
                                if gaps.len() > before {
                                    has_uncovered = true;
                                }
                            } else {
                                has_incomplete = true;
                                gaps.push(missing_gap(
                                    "time",
                                    "Node local UDP source port range or acquisitionport for NTP is unavailable.",
                                ));
                            }
                        }
                    }
                }
            }
        },
    }

    let status = if has_uncovered {
        CoverageStatus::Uncovered
    } else if has_incomplete {
        CoverageStatus::Incomplete
    } else {
        CoverageStatus::Covered
    };
    UdpReturnCoverage { status, gaps }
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
    pub(super) fn has_web(&self) -> bool {
        self.web.is_some()
    }

    /// The same profile for a host where Orbit's own table decides.
    pub(super) fn enforced(&self) -> Self {
        Self {
            mode: PolicyMode::Enforce,
            ..self.clone()
        }
    }

    pub(super) fn without_web(&self) -> Self {
        let mut copy = self.clone();
        copy.web = None;
        copy
    }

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
    pub web_approval: StoredWebApproval,
    pub time: Option<TimeObservation>,
    pub dns: Option<DnsObservation>,
    operators: Vec<(Rule, Option<IpNet>)>,
    web: Option<Web>,
    ssh: u16,
    tunnel: IpNet,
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
    use orbit_hub_core::api::canonical_wireguard_key;
    use orbit_hub_nodes::vpn;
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
    // Use the exact input the Hub issues. This checks hub_node, convergence,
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
    context: WebContext,
) -> HostResult<ResolvedWeb> {
    let matches_ports = |w: &Web| w.http.get() == ports.http && w.https.get() == ports.https;
    let enforce_default = || -> HostResult<Web> {
        Ok(Web {
            http: NonZeroU16::new(ports.http).ok_or_else(unsafe_plan)?,
            https: NonZeroU16::new(ports.https).ok_or_else(unsafe_plan)?,
            quic: true,
        })
    };

    let resolved = match (context, exposure, mode, profile_web) {
        // Private exposure: new previews/selects require web = None; owned stored selections
        // suppress any obsolete web config so checks and VPN staging tighten and lock private.
        (WebContext::New, PublicExposure::None, _, None)
        | (WebContext::Stored(_), PublicExposure::None, _, _) => ResolvedWeb {
            web: None,
            approval: StoredWebApproval::Private,
        },

        // Enforce ingress without explicit web follows the Node's HTTP/HTTPS ports + QUIC.
        (
            WebContext::New
            | WebContext::Stored(StoredWebApproval::Ingress | StoredWebApproval::Legacy),
            PublicExposure::Ingress,
            PolicyMode::Enforce,
            None,
        ) => ResolvedWeb {
            web: Some(enforce_default()?),
            approval: StoredWebApproval::Ingress,
        },

        // Explicit web on ingress (new, owned Ingress, or pre-migration coexist Ingress).
        (
            WebContext::New | WebContext::Stored(StoredWebApproval::Ingress),
            PublicExposure::Ingress,
            PolicyMode::Coexist | PolicyMode::Enforce,
            Some(w),
        )
        | (
            WebContext::Stored(StoredWebApproval::Legacy),
            PublicExposure::Ingress,
            PolicyMode::Coexist,
            Some(w),
        ) if matches_ports(w) => ResolvedWeb {
            web: Some(*w),
            approval: StoredWebApproval::Ingress,
        },

        // Explicit web on direct public routes (new, owned DirectRoutes, or pre-migration coexist).
        (
            WebContext::New | WebContext::Stored(StoredWebApproval::DirectRoutes),
            PublicExposure::DirectRoutes,
            PolicyMode::Coexist | PolicyMode::Enforce,
            Some(w),
        )
        | (
            WebContext::Stored(StoredWebApproval::Legacy),
            PublicExposure::DirectRoutes,
            PolicyMode::Coexist,
            Some(w),
        ) if matches_ports(w) => ResolvedWeb {
            web: Some(*w),
            approval: StoredWebApproval::DirectRoutes,
        },

        // Pre-migration enforce selection without web serving settled direct public routes.
        (
            WebContext::Stored(StoredWebApproval::Legacy | StoredWebApproval::LegacyEnforceDirect),
            PublicExposure::DirectRoutes,
            PolicyMode::Enforce,
            None,
        ) => ResolvedWeb {
            web: Some(enforce_default()?),
            approval: StoredWebApproval::LegacyEnforceDirect,
        },

        _ => return Err(unsafe_plan()),
    };

    if resolved.web.as_ref().is_some_and(|w| {
        w.http == w.https
            || [w.http.get(), w.https.get()]
                .iter()
                .any(|p| [22, ports.ssh].contains(p))
    }) {
        return Err(unsafe_plan());
    }
    Ok(resolved)
}

async fn observe_exposure(
    name: &str,
    node: &Node,
    observed: &orbit_proto::state::NodeState,
) -> HostResult<PublicExposure> {
    let caddy_role = |s: &str| {
        matches!(
            s,
            "app-dev" | "app-prod" | "ingress" | "websocket" | "mail-dev"
        )
    };
    let serves_public = node
        .roles
        .iter()
        .any(|r| PUBLIC_ROLES.contains(&r.role.as_str()));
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
        if !serves_public {
            return Err(host_error());
        }
        return Ok(PublicExposure::DirectRoutes);
    }
    Ok(PublicExposure::None)
}

pub(super) async fn observe(
    name: &str,
    profile: &Profile,
    context: WebContext,
) -> HostResult<HostPolicy> {
    Ok(look(name, profile, context).await?.policy)
}

/// What [`observe`] made of a host, and what it made that of.
struct Observed {
    policy: HostPolicy,
    /// The operator rules that the host was verified to hold.
    rules: Vec<Rule>,
    ports: NodePorts,
}

/// The policy that the host of `profile`, verified as it is now, has once Orbit's own table decides there in place of `ufw`: with the
/// waiting `allows`, and with the web ports of that mode.
pub(super) async fn project(
    name: &str,
    profile: &Profile,
    context: WebContext,
    allows: &[i64],
) -> HostResult<HostPolicy> {
    let Observed {
        policy,
        rules: mut held,
        ports,
    } = look(name, profile, context).await?;
    let mut waiting = rules::list(Some(name)).await.map_err(storage)?;
    waiting.retain(|rule| rule.waiting && allows.contains(&rule.id));
    if waiting.len() != allows.len() {
        return Err(host_error());
    }
    held.append(&mut waiting);
    let mode = PolicyMode::Enforce;
    let web = resolve_web(mode, policy.exposure, ports, profile.web.as_ref(), context)?;
    Ok(HostPolicy {
        operators: public_operators(firewall::ordered(held), policy.tunnel)?,
        web_approval: web.approval,
        web: web.web,
        ..policy
    })
}

async fn look(name: &str, profile: &Profile, context: WebContext) -> HostResult<Observed> {
    let node = db::get_node(name)
        .await
        .map_err(storage)?
        .ok_or_else(|| Refusal::new(404, "not_found", "Node not found."))?;
    let state = laravel::resolve::<AppState>().await.map_err(storage)?;
    // The serving Hub may be an agentless record without any roles. The
    // configured VPN hub can also outlive its role during a transition.
    let control = |role: &str| role == "vpn" || orbit_proto::is_hub_role(role);
    let unsupported = || {
        Refusal::conflict(
            "upcloud.unsupported",
            "This profile cannot protect a Hub, VPN hub or Node without an agent.",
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
    let observed = state.node_states.latest(name).ok_or_else(host_error)?;
    if observed.roles.keys().any(|role| control(role)) {
        return Err(unsupported());
    }
    let fw = observed.firewall.as_ref().ok_or_else(host_error)?;
    if node.platform != "linux"
        || !state.presence.is_online(name)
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
    let resolved = resolve_web(fw.mode, exposure, ports, profile.web.as_ref(), context)?;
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
    let policy = HostPolicy {
        node,
        hub,
        exposure,
        web_approval: resolved.approval,
        time: observed.time,
        dns: observed.dns,
        operators: public_operators(operators.clone(), tunnel)?,
        web: resolved.web,
        ssh: ports.ssh,
        tunnel,
    };
    Ok(Observed {
        policy,
        rules: operators,
        ports,
    })
}

fn verified_rules(mut entries: Vec<Rule>, report: &Report) -> HostResult<Vec<Rule>> {
    // Neither is on the host: one failed, and one waits for `ufw` to be retired.
    entries.retain(|r| r.status != status::FAILED && !r.waiting);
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
    pub(super) fn udp_return_coverage(
        &self,
        profile: &Profile,
        inventory: &Inventory,
    ) -> UdpReturnCoverage {
        let families: BTreeSet<&str> = inventory.public.iter().copied().map(family).collect();
        evaluate_udp_return_coverage(
            profile,
            self.time.as_ref(),
            self.dns.as_ref(),
            Some(&families),
        )
    }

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
    fn private_exposure_omits_web_ports_and_suppresses_obsolete_stored_web() {
        for (mode, p) in [
            (PolicyMode::Enforce, ports(8480, 8443)),
            (PolicyMode::Enforce, ports(8480, 9443)),
            (PolicyMode::Coexist, ports(8480, 8443)),
        ] {
            // New private preview/select without web succeeds and locks Private.
            assert_eq!(
                resolve_web(mode, PublicExposure::None, p, None, WebContext::New).unwrap(),
                ResolvedWeb {
                    web: None,
                    approval: StoredWebApproval::Private,
                },
                "mode={mode:?} ports={p:?}"
            );
            // New private preview/select with explicit web MUST still be refused.
            let override_web = web_tcp(p.http, p.https);
            let err = resolve_web(
                mode,
                PublicExposure::None,
                p,
                Some(&override_web),
                WebContext::New,
            )
            .unwrap_err();
            assert_eq!(err.code, "upcloud.unsafe");

            // Stored selections with no exposure suppress any obsolete web (even mismatched ports)
            // and transition to Private lock.
            let stale_other_ports = web_tcp(80, 443);
            for approval in [
                StoredWebApproval::Legacy,
                StoredWebApproval::Private,
                StoredWebApproval::Ingress,
                StoredWebApproval::DirectRoutes,
                StoredWebApproval::LegacyEnforceDirect,
            ] {
                for web in [None, Some(&override_web), Some(&stale_other_ports)] {
                    assert_eq!(
                        resolve_web(
                            mode,
                            PublicExposure::None,
                            p,
                            web,
                            WebContext::Stored(approval),
                        )
                        .unwrap(),
                        ResolvedWeb {
                            web: None,
                            approval: StoredWebApproval::Private,
                        },
                        "mode={mode:?} ports={p:?} approval={approval:?} web={web:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn ingress_preserves_coexist_and_enforce_and_blocks_broadening_or_exposure_switch() {
        let p = ports(80, 443);
        let coexist_web = web_tcp(80, 443);
        assert_eq!(
            resolve_web(
                PolicyMode::Coexist,
                PublicExposure::Ingress,
                p,
                Some(&coexist_web),
                WebContext::New,
            )
            .unwrap(),
            ResolvedWeb {
                web: Some(coexist_web),
                approval: StoredWebApproval::Ingress,
            }
        );
        assert_eq!(
            resolve_web(
                PolicyMode::Coexist,
                PublicExposure::Ingress,
                p,
                Some(&coexist_web),
                WebContext::Stored(StoredWebApproval::Legacy),
            )
            .unwrap(),
            ResolvedWeb {
                web: Some(coexist_web),
                approval: StoredWebApproval::Ingress,
            }
        );
        assert_eq!(
            resolve_web(
                PolicyMode::Coexist,
                PublicExposure::Ingress,
                p,
                None,
                WebContext::New,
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
                WebContext::New,
            )
            .unwrap(),
            ResolvedWeb {
                web: Some(web_quic(80, 443)),
                approval: StoredWebApproval::Ingress,
            }
        );
        assert_eq!(
            resolve_web(
                PolicyMode::Enforce,
                PublicExposure::Ingress,
                p,
                Some(&coexist_web),
                WebContext::Stored(StoredWebApproval::Ingress),
            )
            .unwrap(),
            ResolvedWeb {
                web: Some(coexist_web),
                approval: StoredWebApproval::Ingress,
            }
        );
        // Previously private, DirectRoutes, or LegacyEnforceDirect selections must refuse Ingress.
        for blocked in [
            StoredWebApproval::Private,
            StoredWebApproval::DirectRoutes,
            StoredWebApproval::LegacyEnforceDirect,
        ] {
            for web in [None, Some(&coexist_web)] {
                assert_eq!(
                    resolve_web(
                        PolicyMode::Enforce,
                        PublicExposure::Ingress,
                        p,
                        web,
                        WebContext::Stored(blocked),
                    )
                    .unwrap_err()
                    .code,
                    "upcloud.unsafe",
                    "blocked={blocked:?} web={web:?}"
                );
            }
        }
        // Mismatched ports and SSH collisions fail closed.
        let wrong_ports = web_tcp(8480, 8443);
        for ctx in [
            WebContext::New,
            WebContext::Stored(StoredWebApproval::Ingress),
            WebContext::Stored(StoredWebApproval::Legacy),
        ] {
            assert_eq!(
                resolve_web(
                    PolicyMode::Coexist,
                    PublicExposure::Ingress,
                    p,
                    Some(&wrong_ports),
                    ctx,
                )
                .unwrap_err()
                .code,
                "upcloud.unsafe"
            );
        }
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
                WebContext::New,
            )
            .unwrap_err()
            .code,
            "upcloud.unsafe"
        );
    }

    #[test]
    fn direct_public_routes_preserve_legacy_enforce_only_and_refuse_new_auto_open() {
        let p = ports(80, 443);
        let explicit = web_tcp(80, 443);
        let wrong_ports = web_tcp(8480, 8443);
        for mode in [PolicyMode::Enforce, PolicyMode::Coexist] {
            // New previews/selects without explicit web never auto-open DirectRoutes.
            assert_eq!(
                resolve_web(mode, PublicExposure::DirectRoutes, p, None, WebContext::New)
                    .unwrap_err()
                    .code,
                "upcloud.unsafe"
            );
            // New previews/selects with matching explicit web succeed and record DirectRoutes.
            assert_eq!(
                resolve_web(
                    mode,
                    PublicExposure::DirectRoutes,
                    p,
                    Some(&explicit),
                    WebContext::New,
                )
                .unwrap(),
                ResolvedWeb {
                    web: Some(explicit),
                    approval: StoredWebApproval::DirectRoutes,
                }
            );
            // Stored DirectRoutes stays valid only with matching ports.
            assert_eq!(
                resolve_web(
                    mode,
                    PublicExposure::DirectRoutes,
                    p,
                    Some(&explicit),
                    WebContext::Stored(StoredWebApproval::DirectRoutes),
                )
                .unwrap(),
                ResolvedWeb {
                    web: Some(explicit),
                    approval: StoredWebApproval::DirectRoutes,
                }
            );
            assert_eq!(
                resolve_web(
                    mode,
                    PublicExposure::DirectRoutes,
                    p,
                    Some(&wrong_ports),
                    WebContext::Stored(StoredWebApproval::DirectRoutes),
                )
                .unwrap_err()
                .code,
                "upcloud.unsafe"
            );
            // Stored Private or Ingress selections must refuse DirectRoutes (no broadening or exposure switch).
            for blocked in [StoredWebApproval::Private, StoredWebApproval::Ingress] {
                for web in [None, Some(&explicit)] {
                    assert_eq!(
                        resolve_web(
                            mode,
                            PublicExposure::DirectRoutes,
                            p,
                            web,
                            WebContext::Stored(blocked),
                        )
                        .unwrap_err()
                        .code,
                        "upcloud.unsafe",
                        "mode={mode:?} blocked={blocked:?} web={web:?}"
                    );
                }
            }
        }
        // Pre-migration enforce selection (public_web IS NULL) without web on DirectRoutes preserves
        // old enforce behavior and migrates to LegacyEnforceDirect for subsequent reconciliations.
        assert_eq!(
            resolve_web(
                PolicyMode::Enforce,
                PublicExposure::DirectRoutes,
                p,
                None,
                WebContext::Stored(StoredWebApproval::Legacy),
            )
            .unwrap(),
            ResolvedWeb {
                web: Some(web_quic(80, 443)),
                approval: StoredWebApproval::LegacyEnforceDirect,
            }
        );
        assert_eq!(
            resolve_web(
                PolicyMode::Enforce,
                PublicExposure::DirectRoutes,
                p,
                None,
                WebContext::Stored(StoredWebApproval::LegacyEnforceDirect),
            )
            .unwrap(),
            ResolvedWeb {
                web: Some(web_quic(80, 443)),
                approval: StoredWebApproval::LegacyEnforceDirect,
            }
        );
        // Pre-migration coexist never allowed web: None, and legacy enforce never allowed explicit web.
        assert_eq!(
            resolve_web(
                PolicyMode::Coexist,
                PublicExposure::DirectRoutes,
                p,
                None,
                WebContext::Stored(StoredWebApproval::Legacy),
            )
            .unwrap_err()
            .code,
            "upcloud.unsafe"
        );
        assert_eq!(
            resolve_web(
                PolicyMode::Enforce,
                PublicExposure::DirectRoutes,
                p,
                Some(&explicit),
                WebContext::Stored(StoredWebApproval::Legacy),
            )
            .unwrap_err()
            .code,
            "upcloud.unsafe"
        );
    }

    fn reply(source: &str, source_port: u16, local_start: u16, local_end: u16) -> Reply {
        Reply {
            source: source.parse().unwrap(),
            source_port: NonZeroU16::new(source_port).unwrap(),
            local_start: NonZeroU16::new(local_start).unwrap(),
            local_end: NonZeroU16::new(local_end).unwrap(),
        }
    }

    fn profile_with_returns(udp_returns: Vec<Reply>) -> Profile {
        Profile {
            uuid: "0414e0d7-4436-4037-9dd8-6eaf47dce599".into(),
            public_ip: "192.0.2.3".parse().unwrap(),
            mode: PolicyMode::Enforce,
            ssh_via_tunnel: true,
            udp_returns,
            web: None,
            public_allow_ids: BTreeSet::new(),
        }
    }

    fn ep(address: &str, port: u16) -> orbit_proto::state::ObservedUdpEndpoint {
        orbit_proto::state::ObservedUdpEndpoint {
            address: address.into(),
            port,
        }
    }

    #[test]
    fn udp_return_coverage_validates_dns_time_ports_families_ranges_and_rotation_supersets() {
        let dns = DnsObservation {
            resolver: Some("systemd-resolved".into()),
            public_upstreams: Some(vec![
                ep("94.237.127.9", 53),
                ep("94.237.40.9", 53),
                ep("2a04:3540:53::1", 53),
                ep("2a04:3544:53::1", 53),
            ]),
            local_port_start: Some(32_768),
            local_port_end: Some(60_999),
            problems: vec![],
            observed_at: None,
        };
        let time = TimeObservation {
            service: Some("chrony".into()),
            synchronized: Some(true),
            source_kind: Some(TimeSourceKind::Fixed),
            public_sources: Some(vec![
                ep("162.159.200.1", 123),
                ep("162.159.200.123", 123),
                ep("2606:4700:f1::1", 123),
                ep("2606:4700:f1::123", 123),
            ]),
            local_port_start: Some(32_768),
            local_port_end: Some(60_999),
            ..TimeObservation::default()
        };
        let families = BTreeSet::from(["IPv4", "IPv6"]);

        let full = vec![
            reply("94.237.127.9", 53, 32_768, 60_999),
            reply("94.237.40.9", 53, 32_768, 60_999),
            reply("2a04:3540:53::1", 53, 32_768, 60_999),
            reply("2a04:3544:53::1", 53, 32_768, 60_999),
            reply("162.159.200.1", 123, 32_768, 60_999),
            reply("162.159.200.123", 123, 32_768, 60_999),
            reply("2606:4700:f1::1", 123, 32_768, 60_999),
            reply("2606:4700:f1::123", 123, 32_768, 60_999),
        ];

        // Exact coverage passes.
        let ok = evaluate_udp_return_coverage(
            &profile_with_returns(full.clone()),
            Some(&time),
            Some(&dns),
            Some(&families),
        );
        assert_eq!(ok.status, CoverageStatus::Covered);
        assert_eq!(ok.gaps, []);

        // Manual old+new rotation superset passes.
        let mut superset = full.clone();
        superset.push(reply("198.51.100.123", 123, 32_768, 60_999));
        superset.push(reply("203.0.113.53", 53, 32_768, 60_999));
        let ok_superset = evaluate_udp_return_coverage(
            &profile_with_returns(superset),
            Some(&time),
            Some(&dns),
            Some(&families),
        );
        assert_eq!(ok_superset.status, CoverageStatus::Covered);

        // Missing IPv6 upstream fails with uncovered_upstream.
        let mut missing_v6 = full.clone();
        missing_v6.retain(|r| r.source != "2606:4700:f1::123".parse::<IpAddr>().unwrap());
        let gap_v6 = evaluate_udp_return_coverage(
            &profile_with_returns(missing_v6),
            Some(&time),
            Some(&dns),
            Some(&families),
        );
        assert_eq!(gap_v6.status, CoverageStatus::Uncovered);
        assert_eq!(gap_v6.gaps.len(), 1);
        assert_eq!(gap_v6.gaps[0].kind, "uncovered_upstream");
        assert_eq!(gap_v6.gaps[0].address.as_deref(), Some("2606:4700:f1::123"));

        // Wrong source port fails with uncovered_source_port.
        let mut wrong_port = full.clone();
        wrong_port[0].source_port = NonZeroU16::new(5353).unwrap();
        let gap_port = evaluate_udp_return_coverage(
            &profile_with_returns(wrong_port),
            Some(&time),
            Some(&dns),
            Some(&families),
        );
        assert_eq!(gap_port.status, CoverageStatus::Uncovered);
        assert_eq!(gap_port.gaps[0].kind, "uncovered_source_port");

        // Narrower local port range fails with uncovered_local_port_range.
        let mut narrow = full.clone();
        narrow[4].local_start = NonZeroU16::new(40_000).unwrap();
        let gap_range = evaluate_udp_return_coverage(
            &profile_with_returns(narrow),
            Some(&time),
            Some(&dns),
            Some(&families),
        );
        assert_eq!(gap_range.status, CoverageStatus::Uncovered);
        assert_eq!(gap_range.gaps[0].kind, "uncovered_local_port_range");

        // Rotating pool NTP fails even when all 4 current snapshot IPs are in udp_returns.
        let mut rotating_time = time.clone();
        rotating_time.source_kind = Some(TimeSourceKind::Rotating);
        let gap_rot = evaluate_udp_return_coverage(
            &profile_with_returns(full.clone()),
            Some(&rotating_time),
            Some(&dns),
            Some(&families),
        );
        assert_eq!(gap_rot.status, CoverageStatus::Uncovered);
        assert!(
            gap_rot
                .gaps
                .iter()
                .any(|g| g.kind == "rotating_time_sources")
        );

        // Missing observations (old agent) report Incomplete, never Covered.
        let missing = evaluate_udp_return_coverage(
            &profile_with_returns(full.clone()),
            None,
            None,
            Some(&families),
        );
        assert_eq!(missing.status, CoverageStatus::Incomplete);
        assert_eq!(missing.gaps.len(), 2);

        // Fixed Chrony acquisitionport is accepted with matching single port or wider range.
        let mut fixed_port_time = time;
        fixed_port_time.local_port_start = Some(41_234);
        fixed_port_time.local_port_end = Some(41_234);
        let mut single_port_returns = full;
        for r in single_port_returns
            .iter_mut()
            .filter(|r| r.source_port.get() == 123)
        {
            r.local_start = NonZeroU16::new(41_234).unwrap();
            r.local_end = NonZeroU16::new(41_234).unwrap();
        }
        let ok_acq = evaluate_udp_return_coverage(
            &profile_with_returns(single_port_returns),
            Some(&fixed_port_time),
            Some(&dns),
            Some(&families),
        );
        assert_eq!(ok_acq.status, CoverageStatus::Covered);

        // Chrony acquisitionport below kernel ephemeral range (e.g. 31234 vs 32768..60999)
        // must fail coverage rather than falsely passing.
        let mut low_acq_time = fixed_port_time;
        low_acq_time.local_port_start = Some(31_234);
        low_acq_time.local_port_end = Some(31_234);
        let default_ephemeral_returns = vec![
            reply("94.237.127.9", 53, 32_768, 60_999),
            reply("94.237.40.9", 53, 32_768, 60_999),
            reply("2a04:3540:53::1", 53, 32_768, 60_999),
            reply("2a04:3544:53::1", 53, 32_768, 60_999),
            reply("162.159.200.1", 123, 32_768, 60_999),
            reply("162.159.200.123", 123, 32_768, 60_999),
            reply("2606:4700:f1::1", 123, 32_768, 60_999),
            reply("2606:4700:f1::123", 123, 32_768, 60_999),
        ];
        let gap_low_acq = evaluate_udp_return_coverage(
            &profile_with_returns(default_ephemeral_returns),
            Some(&low_acq_time),
            Some(&dns),
            Some(&families),
        );
        assert_eq!(gap_low_acq.status, CoverageStatus::Uncovered);
        assert!(
            gap_low_acq
                .gaps
                .iter()
                .all(|g| g.kind == "uncovered_local_port_range")
        );

        // IPv4-only server with dual-stack DNS/time observations passes when IPv4 is covered
        // and still rejects missing IPv4 upstreams.
        let v4_only = BTreeSet::from(["IPv4"]);
        let v4_returns = vec![
            reply("94.237.127.9", 53, 32_768, 60_999),
            reply("94.237.40.9", 53, 32_768, 60_999),
            reply("162.159.200.1", 123, 31_234, 31_234),
            reply("162.159.200.123", 123, 31_234, 31_234),
        ];
        let ok_v4 = evaluate_udp_return_coverage(
            &profile_with_returns(v4_returns.clone()),
            Some(&low_acq_time),
            Some(&dns),
            Some(&v4_only),
        );
        assert_eq!(ok_v4.status, CoverageStatus::Covered);

        let mut missing_dns_v4 = v4_returns;
        missing_dns_v4.remove(1);
        let gap_dns_v4 = evaluate_udp_return_coverage(
            &profile_with_returns(missing_dns_v4),
            Some(&low_acq_time),
            Some(&dns),
            Some(&v4_only),
        );
        assert_eq!(gap_dns_v4.status, CoverageStatus::Uncovered);
        assert_eq!(gap_dns_v4.gaps[0].kind, "uncovered_upstream");
        assert_eq!(gap_dns_v4.gaps[0].address.as_deref(), Some("94.237.40.9"));
    }
}
