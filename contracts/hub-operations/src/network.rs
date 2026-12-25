//! Private network health a Node's agent observes: its WireGuard tunnel, its NATS broker connection, and whether its
//! private and public DNS names resolve.
//!
//! These are observations, never configuration evidence: a value here never marks a Node out of sync and never
//! triggers a repair. Null means unknown (unreadable, or an agent that does not report it), never failure.

use serde::{Deserialize, Serialize};

/// The administrative state of the Node's WireGuard interface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum WireGuardInterfaceState {
    /// The WireGuard device exists and its link is up.
    Up,
    /// The link exists but is administratively down.
    Down,
    /// No WireGuard device has the interface name.
    Missing,
}

/// The active transport path chosen for a Cluster LAN WireGuard peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum WireGuardPeerPath {
    /// Traffic to this peer takes the direct LAN WireGuard endpoint (`/32` route).
    Lan,
    /// Traffic to this peer goes through the VPN hub.
    Hub,
}

/// One peer of the Node's WireGuard device as the kernel runs it. A hub has one entry per Node; a peer has one entry
/// per hub it holds (normally one) plus one entry per configured Cluster LAN peer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct WireGuardPeerObservation {
    /// The peer's WireGuard public key (base64).
    pub public_key: String,
    /// UTC time of the latest completed handshake (RFC 3339), or null before the first.
    #[serde(default)]
    #[cfg_attr(feature = "schema", schemars(extend("format" = "date-time")))]
    pub last_handshake_at: Option<String>,
    /// Bytes received from the peer since the peer was configured.
    #[serde(default)]
    pub rx_bytes: Option<u64>,
    /// Bytes sent to the peer since the peer was configured.
    #[serde(default)]
    pub tx_bytes: Option<u64>,
    /// Chosen path for a Cluster LAN peer (`lan` when direct LAN is active, `hub` when traffic uses the hub);
    /// omitted for non-LAN peers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<WireGuardPeerPath>,
}

/// The Node's WireGuard tunnel, read from the kernel without changing it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct WireGuardObservation {
    /// The interface name the agent read.
    #[serde(default)]
    pub interface: Option<String>,
    /// The interface state, or null when the kernel could not be read.
    #[serde(default)]
    pub interface_state: Option<WireGuardInterfaceState>,
    /// The device's peers sorted by public key, or null when the device is not up or could not be read.
    #[serde(default)]
    pub peers: Option<Vec<WireGuardPeerObservation>>,
    /// UTC time of the local observation (RFC 3339).
    #[serde(default)]
    #[cfg_attr(feature = "schema", schemars(extend("format" = "date-time")))]
    pub observed_at: Option<String>,
}

impl WireGuardObservation {
    /// The observed facts without sampling times, handshake times or byte counters, for state digests: the interface,
    /// its state, each peer key and whether that peer ever completed a handshake.
    pub fn facts(&self) -> impl Serialize + Eq + std::fmt::Debug + '_ {
        (
            &self.interface,
            self.interface_state,
            self.peers.as_ref().map(|peers| {
                peers
                    .iter()
                    .map(|peer| {
                        (
                            &peer.public_key,
                            peer.last_handshake_at.is_some(),
                            peer.path,
                        )
                    })
                    .collect::<Vec<_>>()
            }),
        )
    }
}

/// The agent's own NATS client connection to its broker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum BrokerConnectionState {
    /// The client holds a connection to a broker.
    Connected,
    /// The client lost its connection and is reconnecting.
    Disconnected,
    /// The client has not connected yet.
    Pending,
}

/// The broker the agent connects to and the live state of that connection.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct BrokerObservation {
    /// The live client connection state, or null when unknown.
    #[serde(default)]
    pub state: Option<BrokerConnectionState>,
    /// The effective broker servers as `scheme://host:port`, comma separated. Never carries credentials, userinfo,
    /// paths or queries.
    #[serde(default)]
    pub target: Option<String>,
    /// UTC time of the local observation (RFC 3339).
    #[serde(default)]
    #[cfg_attr(feature = "schema", schemars(extend("format" = "date-time")))]
    pub observed_at: Option<String>,
}

impl BrokerObservation {
    /// The observed facts without the sampling time, for state digests.
    pub fn facts(&self) -> impl Serialize + Eq + std::fmt::Debug + '_ {
        (self.state, &self.target)
    }
}

/// Where the agent found the resolver a DNS probe asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum DnsResolverSource {
    /// The private DNS server of the Node's split DNS link (`/etc/wireguard/<interface>.dns-link`).
    PeerLink,
    /// The private DNS server this Node runs itself, at its saved listen address.
    HubListener,
    /// The first nameserver in the host's `/etc/resolv.conf`, as applications resolve through it.
    HostResolver,
}

/// What one bounded DNS query got.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum DnsProbeOutcome {
    /// The resolver answered with at least one address.
    Resolved,
    /// The resolver answered that the name exists but has no address of the asked type.
    NoAnswer,
    /// The resolver answered that the name does not exist.
    NxDomain,
    /// The resolver answered with a server failure.
    ServFail,
    /// The resolver refused the query.
    Refused,
    /// No answer arrived within the probe's timeout.
    Timeout,
    /// The query could not be sent, or the resolver's host or port refused it.
    Unreachable,
    /// The reply was not a valid answer to the query.
    Malformed,
}

/// One read-only DNS query the agent sent on its probe cadence. Null fields mean unknown.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct DnsProbeObservation {
    /// Where the asked resolver came from, or null when the agent found none to ask.
    #[serde(default)]
    pub source: Option<DnsResolverSource>,
    /// The resolver asked, as `address:port` (IPv6 in brackets), or null when none was found.
    #[serde(default)]
    pub resolver: Option<String>,
    /// The name asked for, such as `hub.orbit` or `example.com`.
    #[serde(default)]
    pub name: Option<String>,
    /// What the query got, or null when no query was sent.
    #[serde(default)]
    pub outcome: Option<DnsProbeOutcome>,
    /// The answered IPv4 addresses, sorted; null unless `outcome` is `resolved`. For the private probe this is the
    /// Node's active private destination for its Gateway.
    #[serde(default)]
    pub addresses: Option<Vec<String>>,
    /// UTC time the query was sent (RFC 3339).
    #[serde(default)]
    #[cfg_attr(feature = "schema", schemars(extend("format" = "date-time")))]
    pub observed_at: Option<String>,
}

impl DnsProbeObservation {
    /// The observed facts without the sampling time, for state digests.
    pub fn facts(&self) -> impl Serialize + Eq + std::fmt::Debug + '_ {
        (
            self.source,
            &self.resolver,
            &self.name,
            self.outcome,
            &self.addresses,
        )
    }
}

/// The Node's continuous DNS resolution probes: a private name through its private resolver and a public name
/// through its host resolver, asked independently so a private DNS outage, a public DNS outage and a broker outage
/// read apart. Read-only: the probes never change resolver configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct DnsResolutionObservation {
    /// The private name (`hub.orbit`) asked of the private resolver, or null before the first probe.
    #[serde(default)]
    pub private: Option<DnsProbeObservation>,
    /// The public name asked of the host resolver, or null before the first probe.
    #[serde(default)]
    pub public: Option<DnsProbeObservation>,
}

impl DnsResolutionObservation {
    /// The observed facts without sampling times, for state digests.
    pub fn facts(&self) -> impl Serialize + Eq + std::fmt::Debug + '_ {
        (
            self.private.as_ref().map(DnsProbeObservation::facts),
            self.public.as_ref().map(DnsProbeObservation::facts),
        )
    }
}

/// How a Node's health signal reads from the Hub. Shared by every observed health signal, so each one reads the same
/// way: `unknown` is never a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum HealthStatus {
    /// Fresh evidence shows the signal working.
    Ok,
    /// Fresh evidence measured a failure; `reason` names it.
    Failing,
    /// No fresh evidence either way; `reason` says why. Never counts as a failure.
    Unknown,
}

/// Why a health signal is `failing` or `unknown`. The first five apply to every observed signal, in this order: the
/// Hub checks them before it reads the observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum HealthReason {
    /// Unknown: the Node has no agent to observe it.
    Agentless,
    /// Unknown: the agent's presence heartbeat expired, so its last report may be out of date.
    Offline,
    /// Unknown: no node state report arrived within the freshness window.
    NoReport,
    /// Unknown: the fresh report carries no such observation, as from an agent built before it.
    NotReported,
    /// Unknown: the observation has no sampling time, or was sampled well before its report.
    StaleObservation,
    /// Unknown: the WireGuard interface is missing, down, or could not be read.
    InterfaceUnavailable,
    /// Unknown: the WireGuard device has no peers.
    NoPeers,
    /// Unknown: no peer has completed a handshake yet.
    NoHandshake,
    /// Failing: the latest handshake is older than WireGuard keeps a session.
    HandshakeExpired,
    /// Failing: the agent's NATS client lost its broker and is reconnecting.
    Disconnected,
    /// Failing: the agent's NATS client has not connected yet.
    Pending,
    /// Unknown: the agent found no resolver to ask, so it sent no query.
    NoResolver,
    /// Failing: the DNS query got no address: an error answer, no answer in time, or an unreachable resolver.
    /// `outcome` names which.
    ResolutionFailed,
    /// Unknown: the private DNS probe got no address for `hub.orbit`, so no private route was observed.
    RouteUnobserved,
    /// Unknown: the Hub has no intended private destination for `hub.orbit` to compare with.
    NoIntendedRoute,
    /// Failing: the private destination the Node resolved differs from the one the Hub intends.
    RouteMismatch,
}

/// One WireGuard peer and how its handshake reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct WireGuardPeerHealth {
    /// The peer's WireGuard public key (base64).
    pub public_key: String,
    /// `ok` with a handshake inside WireGuard's session lifetime, `failing` once it expired, `unknown` before the
    /// first.
    pub status: HealthStatus,
    /// Why the peer is not `ok`; null when it is.
    pub reason: Option<HealthReason>,
    /// UTC time of the latest completed handshake (RFC 3339), or null before the first.
    #[cfg_attr(feature = "schema", schemars(extend("format" = "date-time")))]
    pub last_handshake_at: Option<String>,
    /// Bytes received from the peer since the peer was configured.
    pub rx_bytes: Option<u64>,
    /// Bytes sent to the peer since the peer was configured.
    pub tx_bytes: Option<u64>,
    /// Chosen path for a Cluster LAN peer (`lan` when direct LAN is active, `hub` when traffic uses the hub);
    /// omitted for non-LAN peers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<WireGuardPeerPath>,
}

/// The Node's WireGuard tunnel health as the Hub reads its latest report. An observation only: it never marks the
/// Node out of sync and never triggers a repair.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct WireGuardHealth {
    /// `ok` when at least one peer has a live handshake, `failing` when every handshake the peers completed has
    /// expired, else `unknown`.
    pub status: HealthStatus,
    /// Why the tunnel is not `ok`; null when it is.
    pub reason: Option<HealthReason>,
    /// UTC time the agent sampled the tunnel (RFC 3339), or null without an observation.
    #[cfg_attr(feature = "schema", schemars(extend("format" = "date-time")))]
    pub observed_at: Option<String>,
    /// The interface name the agent read.
    pub interface: Option<String>,
    /// The interface state, or null when unknown.
    pub interface_state: Option<WireGuardInterfaceState>,
    /// Every peer sorted by public key: a hub lists one per Node, a Node one per hub it holds. Null when the device
    /// is not up or the observation is not usable.
    pub peers: Option<Vec<WireGuardPeerHealth>>,
}

/// The health of the agent's NATS broker connection as the Hub reads its latest report. An observation only: it
/// never marks the Node out of sync and never triggers a repair. Neither target carries credentials.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct BrokerHealth {
    /// `ok` when connected, `failing` when disconnected or still connecting, else `unknown`. A target other than
    /// the configured one (as during a hub switch) shows in `target_matches` only.
    pub status: HealthStatus,
    /// Why the connection is not `ok`; null when it is.
    pub reason: Option<HealthReason>,
    /// UTC time the agent sampled the connection (RFC 3339), or null without an observation.
    #[cfg_attr(feature = "schema", schemars(extend("format" = "date-time")))]
    pub observed_at: Option<String>,
    /// The live client connection state, or null when unknown.
    pub state: Option<BrokerConnectionState>,
    /// The broker servers the agent uses as `scheme://host:port`, comma separated, or null when unknown.
    pub target: Option<String>,
    /// The broker servers the Hub tells agents to use, in the same form.
    pub configured_target: Option<String>,
    /// Whether `target` names the same servers as `configured_target`; null when either is unknown.
    pub target_matches: Option<bool>,
}

/// One DNS resolution probe as the Hub reads the agent's latest report. An observation only: it never marks the Node
/// out of sync and never triggers a repair.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct DnsProbeHealth {
    /// `ok` when the query resolved, `failing` when the online node's latest probe got no address, else `unknown`.
    pub status: HealthStatus,
    /// Why the probe is not `ok`; null when it is.
    pub reason: Option<HealthReason>,
    /// UTC time the agent sent the query (RFC 3339), or null without a usable observation.
    #[cfg_attr(feature = "schema", schemars(extend("format" = "date-time")))]
    pub observed_at: Option<String>,
    /// Where the agent found the resolver it asked: the resolver it selected.
    pub source: Option<DnsResolverSource>,
    /// The resolver asked, as `address:port`.
    pub resolver: Option<String>,
    /// The name asked for.
    pub name: Option<String>,
    /// What the query got.
    pub outcome: Option<DnsProbeOutcome>,
    /// The answered IPv4 addresses, sorted; null unless `outcome` is `resolved`.
    pub addresses: Option<Vec<String>>,
}

/// The Node's private and public DNS resolution as the Hub reads them, each on its own: a private DNS outage, a
/// public DNS outage and a broker outage (`broker`) read apart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct DnsResolutionHealth {
    /// `hub.orbit` asked of the Node's private resolver.
    pub private: DnsProbeHealth,
    /// A fixed public name asked of the Node's host resolver.
    pub public: DnsProbeHealth,
}

/// The private destination the Node's resolver gives `hub.orbit`, compared with the one the Hub intends. Read
/// from the online node's latest private DNS probe; never claimed verified without live evidence of the intended destination alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct PrivateRouteHealth {
    /// `ok` when the observed destination is the intended one, `failing` when it differs, else `unknown`.
    pub status: HealthStatus,
    /// Why the route is not `ok`; null when it is.
    pub reason: Option<HealthReason>,
    /// UTC time of the private DNS probe (RFC 3339), or null without a usable observation.
    #[cfg_attr(feature = "schema", schemars(extend("format" = "date-time")))]
    pub observed_at: Option<String>,
    /// The private name the route is read for: `hub.orbit`, or `gateway.orbit` when that is the one the agent asked. The
    /// Hub's zone answers both alike.
    pub name: String,
    /// The private resolver the Node selected and asked, as `address:port`, or null when unknown.
    pub resolver: Option<String>,
    /// The IPv4 addresses the Node's resolver answered, sorted: the active private destination. Null when unknown.
    pub observed: Option<Vec<String>>,
    /// The IPv4 address the Hub's private zone answers for the name, or null when it has none.
    pub intended: Option<String>,
    /// Whether the online node's latest probe shows the intended destination and nothing else. True exactly when `status` is `ok`.
    pub verified: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wireguard(handshake: Option<&str>, rx: u64) -> WireGuardObservation {
        WireGuardObservation {
            interface: Some("orbit".into()),
            interface_state: Some(WireGuardInterfaceState::Up),
            peers: Some(vec![WireGuardPeerObservation {
                public_key: "k".into(),
                last_handshake_at: handshake.map(Into::into),
                rx_bytes: Some(rx),
                tx_bytes: Some(rx * 2),
                path: None,
            }]),
            observed_at: Some("2026-12-18T00:00:00Z".into()),
        }
    }

    fn facts(value: &WireGuardObservation) -> serde_json::Value {
        serde_json::to_value(value.facts()).unwrap()
    }

    #[test]
    fn wireguard_facts_ignore_advancing_counters_and_times() {
        let before = wireguard(Some("2026-12-18T00:00:00Z"), 10);
        let mut after = wireguard(Some("2026-12-18T00:02:00Z"), 99_000);
        after.observed_at = Some("2026-12-18T00:02:05Z".into());
        assert_eq!(facts(&before), facts(&after));
        // A first handshake, a lost interface or another peer is a change.
        assert_ne!(facts(&wireguard(None, 0)), facts(&before));
        let mut with_path = before.clone();
        with_path.peers.as_mut().unwrap()[0].path = Some(WireGuardPeerPath::Lan);
        assert_ne!(facts(&before), facts(&with_path));
        after.interface_state = Some(WireGuardInterfaceState::Down);
        after.peers = None;
        assert_ne!(facts(&before), facts(&after));
    }

    #[test]
    fn partial_observations_decode_as_unknown() {
        let wg: WireGuardObservation = serde_json::from_str("{}").unwrap();
        assert_eq!(wg, WireGuardObservation::default());
        let broker: BrokerObservation = serde_json::from_str(r#"{"state":"connected"}"#).unwrap();
        assert_eq!(broker.state, Some(BrokerConnectionState::Connected));
        assert_eq!(broker.target, None);
        let dns: DnsResolutionObservation = serde_json::from_str("{}").unwrap();
        assert_eq!(dns, DnsResolutionObservation::default());
        let dns: DnsResolutionObservation =
            serde_json::from_str(r#"{"private":{"outcome":"timeout"}}"#).unwrap();
        let private = dns.private.unwrap();
        assert_eq!(private.outcome, Some(DnsProbeOutcome::Timeout));
        assert_eq!((private.source, private.addresses), (None, None));
        assert_eq!(dns.public, None);
    }

    fn probe(outcome: DnsProbeOutcome, at: &str) -> DnsProbeObservation {
        DnsProbeObservation {
            source: Some(DnsResolverSource::PeerLink),
            resolver: Some("10.6.0.1:53".into()),
            name: Some("hub.orbit".into()),
            outcome: Some(outcome),
            addresses: (outcome == DnsProbeOutcome::Resolved).then(|| vec!["10.6.0.2".into()]),
            observed_at: Some(at.into()),
        }
    }

    #[test]
    fn dns_resolution_facts_ignore_sampling_times() {
        let before = DnsResolutionObservation {
            private: Some(probe(DnsProbeOutcome::Resolved, "2026-12-18T00:00:00Z")),
            public: None,
        };
        let after = DnsResolutionObservation {
            private: Some(probe(DnsProbeOutcome::Resolved, "2026-12-18T00:00:30Z")),
            public: None,
        };
        let facts = |v: &DnsResolutionObservation| serde_json::to_value(v.facts()).unwrap();
        assert_eq!(facts(&before), facts(&after));
        let failed = DnsResolutionObservation {
            private: Some(probe(DnsProbeOutcome::Timeout, "2026-12-18T00:00:30Z")),
            public: None,
        };
        assert_ne!(facts(&before), facts(&failed));
    }
}
