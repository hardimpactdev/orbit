//! Linux time synchronization and public DNS upstream observations shared by agent reports,
//! Node snapshots, Doctor reads, and UpCloud UDP-return validation.

use serde::{Deserialize, Serialize};

/// Maximum acceptable clock offset in microseconds before Doctor flags drift (1 second).
pub const MAX_HEALTHY_OFFSET_MICROS: i64 = 1_000_000;

/// One observed public UDP upstream endpoint (canonical numeric IP literal and remote UDP port).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ObservedUdpEndpoint {
    /// Canonical numeric IPv4 or IPv6 literal.
    pub address: String,
    /// Remote UDP port (such as 53 for DNS or 123 for NTP).
    pub port: u16,
}

/// How a Node's active time service selects its NTP sources.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum TimeSourceKind {
    /// All configured public NTP sources are explicit numeric IP literals.
    Fixed,
    /// Configured NTP sources include pools or hostnames whose IPs can rotate.
    Rotating,
    /// Configured NTP sources mix fixed numeric IPs with pools, hostnames, or unexpected runtime IPs.
    Mixed,
    /// Clock is managed by the host kernel (container) or only local/private time sources.
    Local,
}

/// Linux time synchronization observation. Null fields mean unknown or unavailable.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct TimeObservation {
    /// Active time synchronization service (`chrony`, `systemd-timesyncd`, `host`, `none`, or
    /// another detected daemon name).
    pub service: Option<String>,
    /// Whether the system clock is currently synchronized.
    pub synchronized: Option<bool>,
    /// Signed system clock offset in microseconds when reliably reported by the time daemon.
    pub offset_micros: Option<i64>,
    /// Current NTP stratum (1 to 15 when synchronized).
    pub stratum: Option<u8>,
    /// Currently reachable selected NTP reference address or name, or null when none or unknown.
    pub reference: Option<String>,
    /// Count of configured time sources currently reachable.
    pub reachable_sources: Option<u32>,
    /// Total count of configured time sources.
    pub total_sources: Option<u32>,
    /// Whether configured NTP sources are fixed numeric IPs, rotating pools/hostnames, mixed,
    /// or local-only.
    pub source_kind: Option<TimeSourceKind>,
    /// Active public NTP source endpoints (IPv4 and IPv6) with remote UDP ports, or null when
    /// evidence is unavailable.
    pub public_sources: Option<Vec<ObservedUdpEndpoint>>,
    /// Lower bound of the effective local UDP source port range for NTP queries (equal to
    /// `local_port_end` when Chrony pins `acquisitionport`).
    pub local_port_start: Option<u16>,
    /// Upper bound of the effective local UDP source port range for NTP queries.
    pub local_port_end: Option<u16>,
    /// Diagnostic warning codes observed on this Node.
    #[serde(default)]
    pub problems: Vec<String>,
    /// UTC time of the local observation (RFC 3339).
    #[cfg_attr(feature = "schema", schemars(extend("format" = "date-time")))]
    pub observed_at: Option<String>,
}

impl TimeObservation {
    /// Whether the reported offset (when present) stays within [`MAX_HEALTHY_OFFSET_MICROS`].
    #[must_use]
    pub fn offset_within_limit(&self) -> bool {
        self.offset_micros
            .is_none_or(|micros| micros.saturating_abs() <= MAX_HEALTHY_OFFSET_MICROS)
    }

    /// Observed facts without sampling times or sub-threshold offset jitter, for state digests and
    /// event deduplication.
    pub fn facts(&self) -> impl Serialize + Eq + std::fmt::Debug + '_ {
        #[derive(Debug, PartialEq, Eq, Serialize)]
        struct Facts<'a> {
            service: &'a Option<String>,
            synchronized: Option<bool>,
            offset_within_limit: bool,
            stratum: Option<u8>,
            reference: &'a Option<String>,
            reachable_sources: Option<u32>,
            total_sources: Option<u32>,
            source_kind: Option<TimeSourceKind>,
            public_sources: &'a Option<Vec<ObservedUdpEndpoint>>,
            local_port_start: Option<u16>,
            local_port_end: Option<u16>,
            problems: &'a [String],
        }
        Facts {
            service: &self.service,
            synchronized: self.synchronized,
            offset_within_limit: self.offset_within_limit(),
            stratum: self.stratum,
            reference: &self.reference,
            reachable_sources: self.reachable_sources,
            total_sources: self.total_sources,
            source_kind: self.source_kind,
            public_sources: &self.public_sources,
            local_port_start: self.local_port_start,
            local_port_end: self.local_port_end,
            problems: &self.problems,
        }
    }
}

/// Linux public DNS upstream observation. Null fields mean unknown or unavailable.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct DnsObservation {
    /// Active host resolver source (`systemd-resolved` or `resolv.conf`), or null if unknown.
    pub resolver: Option<String>,
    /// Active public DNS upstream endpoints (IPv4 and IPv6), excluding loopback stubs, LAN/private
    /// addresses, and tunnel or split-DNS-only links. Null means evidence is unavailable.
    pub public_upstreams: Option<Vec<ObservedUdpEndpoint>>,
    /// Lower bound of the host's local UDP source port range for DNS queries.
    pub local_port_start: Option<u16>,
    /// Upper bound of the host's local UDP source port range for DNS queries.
    pub local_port_end: Option<u16>,
    /// Diagnostic warning codes observed for DNS upstream detection.
    #[serde(default)]
    pub problems: Vec<String>,
    /// UTC time of the local observation (RFC 3339).
    #[cfg_attr(feature = "schema", schemars(extend("format" = "date-time")))]
    pub observed_at: Option<String>,
}

impl DnsObservation {
    /// Observed facts without sampling times, for state digests and event deduplication.
    pub fn facts(&self) -> impl Serialize + Eq + std::fmt::Debug + '_ {
        #[derive(Debug, PartialEq, Eq, Serialize)]
        struct Facts<'a> {
            resolver: &'a Option<String>,
            public_upstreams: &'a Option<Vec<ObservedUdpEndpoint>>,
            local_port_start: Option<u16>,
            local_port_end: Option<u16>,
            problems: &'a [String],
        }
        Facts {
            resolver: &self.resolver,
            public_upstreams: &self.public_upstreams,
            local_port_start: self.local_port_start,
            local_port_end: self.local_port_end,
            problems: &self.problems,
        }
    }
}
