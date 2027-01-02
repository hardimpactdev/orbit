//! The staged switch of a node's hub endpoints: the NATS broker it reaches and the WireGuard hub it reaches it over.
//!
//! Moving either can cut the node off from the connection that brings the Hub's orders, NATS or the message bus, so a
//! switch is authorized up front. The Hub dispatches one [`HubSwitchPrepare`] bound to an Operation, a stable step and an
//! explicit deadline; the Orbit Agent persists it with the endpoints it had before ([`HubSwitchState`]) before it touches
//! anything, then switches,
//! and either receives the confirmation or rolls back to the prior endpoints on its own, with no connection at all. Only
//! an order for the same Operation and step confirms, over whichever connection it comes; a connection alone does not.
//!
//! Permission never outlives its deadline: an expired deadline or a wall clock that went backwards (an uncertain
//! clock) ends it, also across restarts, because the deadline and the latest observed time are persisted.
//!
//! A switch that moves the WireGuard hub also carries the node's tunnel. A peer re-points its one hub peer at
//! [`HubEndpoints::vpn_hub_endpoint`]; the destination hub stages [`WireGuardHubPlan`] passively with its prepare and
//! becomes the hub only on execute. The Orbit Agent renders both interface files at prepare, while the old control
//! channel still answers, and persists them as [`WireGuardPlan`]: switch and rollback then run from that file alone.
//! The former hub is fenced ([`action::VPN_HUB_FENCE`](crate::action::VPN_HUB_FENCE)) and retired
//! ([`action::VPN_HUB_RETIRE`](crate::action::VPN_HUB_RETIRE)) with its private DNS left as it is; a fenced hub is
//! never brought back by a rollback.
//!
//! A switch that moves the broker itself also moves its populated JetStream store, and once the source broker is
//! fenced no NATS exists to carry an archive or an order. So every post-fence step is authorized while the old broker
//! still runs: the destination installs the broker passively ([`BrokerPassiveInstall`]), and both sides receive a
//! [`BrokerHandoffStage`] under one operation key ([`HandoffKey`]). After the fence the source exports the stopped
//! store encrypted under that key with a non-secret [`BrokerManifest`], and the destination pulls it from the source
//! over direct WireGuard HTTPS (the certificate pinned by the stage, each request authenticated by the key), imports
//! it, verifies it and only then starts its broker. The broker actions
//! ([`action::BROKER_PASSIVE_INSTALL`](crate::action::BROKER_PASSIVE_INSTALL) and the rest of `broker.*`) are separate
//! from the WireGuard hub's `vpn.hub_fence` and `vpn.hub_retire`.

use std::fmt;
use std::net::Ipv4Addr;

use base64::Engine as _;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The version of [`HubSwitchState`] this build writes and reads.
pub const STATE_VERSION: u32 = 1;

/// The longest a prepared switch may stay authorized, from preparation to its deadline.
pub const MAX_SWITCH_WINDOW_SECONDS: i64 = 3600;

/// The longest step id.
pub const MAX_STEP_ID_LEN: usize = 128;

/// The endpoints a staged switch moves. Every other node setting (DNS, node name, roles) stays outside it and so is
/// never changed by a switch or its rollback. That goes for the message bus, whose address comes with the node's
/// certificate ([`crate::node_key::Certified`]), and for the Hub's HTTP origin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HubEndpoints {
    /// The NATS broker URL (`nats://` or `tls://`).
    pub nats_url: String,
    /// The WireGuard hub peer endpoint (`host:port`), when the switch also moves the VPN hub.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vpn_hub_endpoint: Option<String>,
    /// The WireGuard hub peer's public key (base64 of 32 bytes); present exactly when the endpoint is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vpn_hub_public_key: Option<String>,
}

impl HubEndpoints {
    /// Endpoints that only name a NATS broker.
    pub fn nats(url: impl Into<String>) -> Self {
        Self {
            nats_url: url.into(),
            vpn_hub_endpoint: None,
            vpn_hub_public_key: None,
        }
    }

    /// Checks the shape of every field.
    ///
    /// # Errors
    ///
    /// [`HubSwitchError::InvalidEndpoints`] naming the field.
    pub fn validate(&self) -> Result<(), HubSwitchError> {
        let url = self.nats_url.as_str();
        let rest = url
            .strip_prefix("nats://")
            .or_else(|| url.strip_prefix("tls://"));
        if !rest.is_some_and(|rest| !rest.is_empty() && clean(rest) && rest.len() < 512) {
            return Err(HubSwitchError::InvalidEndpoints("nats_url"));
        }
        match (&self.vpn_hub_endpoint, &self.vpn_hub_public_key) {
            (None, None) => Ok(()),
            (Some(endpoint), Some(key)) => {
                let port = endpoint
                    .rsplit_once(':')
                    .and_then(|(host, port)| (!host.is_empty()).then_some(port))
                    .and_then(|port| port.parse::<u16>().ok());
                if !(clean(endpoint) && port.is_some_and(|p| p > 0)) {
                    return Err(HubSwitchError::InvalidEndpoints("vpn_hub_endpoint"));
                }
                let decoded = base64::engine::general_purpose::STANDARD.decode(key);
                if !decoded.is_ok_and(|bytes| bytes.len() == 32) {
                    return Err(HubSwitchError::InvalidEndpoints("vpn_hub_public_key"));
                }
                Ok(())
            }
            _ => Err(HubSwitchError::InvalidEndpoints("vpn_hub")),
        }
    }
}

fn clean(value: &str) -> bool {
    !value.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// The step a switch, confirmation or rollback names: the Operation and its stable step id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HubSwitchStep {
    pub operation_id: Uuid,
    pub step_id: String,
}

/// The Hub-dispatched authorization of one switch. Replaying it with the same step is idempotent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HubSwitchPrepare {
    pub operation_id: Uuid,
    /// Stable across retries of the same step, so a replay is recognized.
    pub step_id: String,
    /// The endpoints to switch to.
    pub destination: HubEndpoints,
    /// When permission to stay switched without confirmation ends.
    pub deadline: DateTime<Utc>,
    /// On the destination hub: the hub this node becomes. Staged passively by the prepare, applied by the execute.
    /// Never together with the destination's `vpn_hub_*` fields, which re-point a peer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wireguard_hub: Option<WireGuardHubPlan>,
}

impl HubSwitchPrepare {
    /// The step this prepare authorizes.
    pub fn step(&self) -> HubSwitchStep {
        HubSwitchStep {
            operation_id: self.operation_id,
            step_id: self.step_id.clone(),
        }
    }

    /// Checks the fields that do not depend on time.
    ///
    /// # Errors
    ///
    /// [`HubSwitchError::InvalidStep`] or [`HubSwitchError::InvalidEndpoints`].
    pub fn validate_shape(&self) -> Result<(), HubSwitchError> {
        if !valid_step_id(&self.step_id) {
            return Err(HubSwitchError::InvalidStep);
        }
        self.destination.validate()?;
        if let Some(hub) = &self.wireguard_hub {
            if self.destination.vpn_hub_endpoint.is_some() {
                return Err(HubSwitchError::InvalidEndpoints("wireguard_hub"));
            }
            hub.validate()?;
        }
        Ok(())
    }

    /// Whether the switch moves this node's WireGuard tunnel: as a peer to another hub, or into the hub itself.
    pub fn moves_wireguard(&self) -> bool {
        self.wireguard_hub.is_some() || self.destination.vpn_hub_endpoint.is_some()
    }

    /// Checks the prepare as received at `now`: its shape, and a deadline after `now` within
    /// [`MAX_SWITCH_WINDOW_SECONDS`].
    ///
    /// # Errors
    ///
    /// As [`Self::validate_shape`], [`HubSwitchError::DeadlinePassed`] or [`HubSwitchError::DeadlineTooFar`].
    pub fn validate(&self, now: DateTime<Utc>) -> Result<(), HubSwitchError> {
        self.validate_shape()?;
        check_window(now, self.deadline)
    }
}

/// The most peers a hub plan holds; the hub action's own limit.
pub const MAX_HUB_PEERS: usize = 4096;

/// The hub a destination node becomes: its address in the VPN subnet, its listener and every peer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireGuardHubPlan {
    /// The hub's own address with the VPN subnet's prefix, such as `10.6.0.1/24`.
    pub address: String,
    pub listen_port: u16,
    pub peers: Vec<WireGuardHubPeer>,
}

/// One peer of a [`WireGuardHubPlan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireGuardHubPeer {
    pub name: String,
    pub public_key: String,
    pub address: Ipv4Addr,
}

impl WireGuardHubPlan {
    /// Checks the shape; the Orbit Agent checks the subnet and duplicates when it renders the hub file.
    ///
    /// # Errors
    ///
    /// [`HubSwitchError::InvalidEndpoints`] naming the field.
    pub fn validate(&self) -> Result<(), HubSwitchError> {
        let cidr = self.address.split_once('/').and_then(|(ip, prefix)| {
            ip.parse::<Ipv4Addr>().ok()?;
            prefix.parse::<u8>().ok().filter(|p| (1..=32).contains(p))
        });
        if cidr.is_none() {
            return Err(HubSwitchError::InvalidEndpoints("wireguard_hub.address"));
        }
        if self.listen_port == 0 {
            return Err(HubSwitchError::InvalidEndpoints(
                "wireguard_hub.listen_port",
            ));
        }
        if self.peers.len() > MAX_HUB_PEERS {
            return Err(HubSwitchError::InvalidEndpoints("wireguard_hub.peers"));
        }
        if !self
            .peers
            .iter()
            .all(|peer| is_public_key(&peer.public_key))
        {
            return Err(HubSwitchError::InvalidEndpoints(
                "wireguard_hub.peers.public_key",
            ));
        }
        Ok(())
    }
}

fn is_public_key(key: &str) -> bool {
    base64::engine::general_purpose::STANDARD
        .decode(key)
        .is_ok_and(|bytes| bytes.len() == 32)
}

/// One side of a WireGuard switch as the node holds it on disk: the interface file (no key, no hook) and whether the
/// node keeps IPv4 forwarding on as a hub.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireGuardConfig {
    /// The interface file's text; `None` when the node has no interface on this side.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<String>,
    #[serde(default)]
    pub forwarding: bool,
}

/// The complete local plan of a WireGuard switch, persisted with the switch before the interface changes: the
/// interface the node had (the rollback) and the one it switches to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireGuardPlan {
    /// The interface the plan applies to.
    pub interface: String,
    pub prior: WireGuardConfig,
    pub destination: WireGuardConfig,
}

impl WireGuardPlan {
    fn validate(&self) -> Result<(), HubSwitchError> {
        let interface_ok = (1..=15).contains(&self.interface.len())
            && self
                .interface
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
        if !interface_ok || self.destination.config.is_none() {
            return Err(HubSwitchError::InvalidState);
        }
        Ok(())
    }
}

/// The params of `vpn.hub_fence` and `vpn.hub_retire`: the Operation and step that take the former hub out of service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HubRetirement {
    pub operation_id: Uuid,
    pub step_id: String,
}

impl HubRetirement {
    /// # Errors
    ///
    /// [`HubSwitchError::InvalidStep`].
    pub fn validate(&self) -> Result<(), HubSwitchError> {
        if valid_step_id(&self.step_id) {
            Ok(())
        } else {
            Err(HubSwitchError::InvalidStep)
        }
    }
}

/// The length of a [`HandoffKey`] in bytes.
pub const HANDOFF_KEY_LEN: usize = 32;

/// The operation key of one broker handoff: 32 random bytes, base64, made by the Hub and sent in the sealed stage
/// orders of the source and the destination only. It encrypts and authenticates the JetStream archive and
/// authenticates every request of the WireGuard pull. `Debug` never shows it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct HandoffKey(crate::nats::Secret);

impl HandoffKey {
    pub fn new(base64: impl Into<String>) -> Self {
        Self(crate::nats::Secret::new(base64))
    }

    /// The key bytes. Never log them.
    ///
    /// # Errors
    ///
    /// [`HubSwitchError::InvalidEndpoints`] (`key`) unless the text is base64 of exactly 32 bytes.
    pub fn bytes(&self) -> Result<zeroize::Zeroizing<[u8; HANDOFF_KEY_LEN]>, HubSwitchError> {
        let decoded = zeroize::Zeroizing::new(
            base64::engine::general_purpose::STANDARD
                .decode(self.0.expose())
                .map_err(|_| HubSwitchError::InvalidEndpoints("key"))?,
        );
        let mut out = zeroize::Zeroizing::new([0u8; HANDOFF_KEY_LEN]);
        if decoded.len() != HANDOFF_KEY_LEN {
            return Err(HubSwitchError::InvalidEndpoints("key"));
        }
        out.copy_from_slice(&decoded);
        Ok(out)
    }
}

impl fmt::Debug for HandoffKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// The params of a broker handoff step that needs nothing but its binding: `broker.source_fence`, `broker.export`,
/// `broker.pull_import`, `broker.activate` and `broker.retire`. Separate from the WireGuard hub's
/// [`HubRetirement`]: fencing a broker never touches the tunnel, and the reverse.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrokerHandoffStep {
    pub operation_id: Uuid,
    pub step_id: String,
}

impl BrokerHandoffStep {
    /// # Errors
    ///
    /// [`HubSwitchError::InvalidStep`].
    pub fn validate(&self) -> Result<(), HubSwitchError> {
        if valid_step_id(&self.step_id) {
            Ok(())
        } else {
            Err(HubSwitchError::InvalidStep)
        }
    }
}

/// `broker.passive_install`: the destination installs the pinned broker, its unit and its validated config, and
/// leaves `nats-server.service` stopped until the populated store is imported and verified.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrokerPassiveInstall {
    pub operation_id: Uuid,
    pub step_id: String,
    pub config: crate::nats::BrokerConfig,
    /// The source broker's `server_name`, kept so the moved store keeps its identity. `None` keeps the
    /// destination's own, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_name: Option<String>,
}

impl BrokerPassiveInstall {
    /// # Errors
    ///
    /// [`HubSwitchError::InvalidStep`] or [`HubSwitchError::InvalidEndpoints`] (`server_name`).
    pub fn validate(&self) -> Result<(), HubSwitchError> {
        if !valid_step_id(&self.step_id) {
            return Err(HubSwitchError::InvalidStep);
        }
        if let Some(name) = &self.server_name
            && !valid_server_name(name)
        {
            return Err(HubSwitchError::InvalidEndpoints("server_name"));
        }
        Ok(())
    }
}

/// Whether `name` is 1-128 ASCII letters, digits, `.`, `_` or `-`: a `server_name` safe to render.
pub fn valid_server_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_STEP_ID_LEN
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// The side of a staged broker handoff a node takes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum BrokerHandoffSide {
    /// The broker being moved: after its fence it exports the stopped store and serves it over HTTPS on its WireGuard
    /// address to the one puller, and to no one else.
    Source {
        /// The HTTPS listener on the source's WireGuard address.
        listen: std::net::SocketAddr,
        /// The destination's WireGuard address: the only peer the listener answers.
        puller: std::net::IpAddr,
    },
    /// The broker's new host: it pulls the archive from the source, imports and verifies it, then starts the broker.
    Destination {
        /// The source's HTTPS listener, as its own stage answered.
        source: std::net::SocketAddr,
        /// SHA-256 (hex) of the source's certificate DER, as its own stage answered: the pull trusts only it.
        certificate_sha256: String,
    },
}

/// `broker.handoff_stage`: authorizes every post-fence step of one side while the old broker still runs, because no
/// NATS carries any order after the fence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrokerHandoffStage {
    pub operation_id: Uuid,
    pub step_id: String,
    pub key: HandoffKey,
    /// When the staged transfer stops being served or pulled.
    pub deadline: DateTime<Utc>,
    pub side: BrokerHandoffSide,
}

impl BrokerHandoffStage {
    pub fn step(&self) -> BrokerHandoffStep {
        BrokerHandoffStep {
            operation_id: self.operation_id,
            step_id: self.step_id.clone(),
        }
    }

    /// Checks the shape, the key and, at `now`, the deadline.
    ///
    /// # Errors
    ///
    /// A [`HubSwitchError`] naming what is wrong.
    pub fn validate(&self, now: DateTime<Utc>) -> Result<(), HubSwitchError> {
        self.validate_shape()?;
        check_window(now, self.deadline)
    }

    /// Checks everything that does not depend on time.
    ///
    /// # Errors
    ///
    /// A [`HubSwitchError`] naming what is wrong.
    pub fn validate_shape(&self) -> Result<(), HubSwitchError> {
        if !valid_step_id(&self.step_id) {
            return Err(HubSwitchError::InvalidStep);
        }
        self.key.bytes()?;
        match &self.side {
            BrokerHandoffSide::Source { listen, puller } => {
                if listen.port() == 0 || listen.ip().is_unspecified() {
                    return Err(HubSwitchError::InvalidEndpoints("side.source.listen"));
                }
                if puller.is_unspecified() || *puller == listen.ip() {
                    return Err(HubSwitchError::InvalidEndpoints("side.source.puller"));
                }
            }
            BrokerHandoffSide::Destination {
                source,
                certificate_sha256,
            } => {
                if source.port() == 0 || source.ip().is_unspecified() {
                    return Err(HubSwitchError::InvalidEndpoints("side.destination.source"));
                }
                if !is_sha256_hex(certificate_sha256) {
                    return Err(HubSwitchError::InvalidEndpoints(
                        "side.destination.certificate_sha256",
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Whether `value` is a lowercase hex SHA-256.
pub fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The version of [`BrokerManifest`] this build writes and reads.
pub const MANIFEST_VERSION: u32 = 1;

/// One JetStream stream in a moved store, with its durable consumers.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StreamManifest {
    pub account: String,
    pub stream: String,
    /// The stream's durable consumers, sorted.
    pub consumers: Vec<String>,
}

/// The non-secret manifest of an exported broker store. The source publishes it beside the encrypted archive; the
/// destination checks the archive against it before decrypting, and the restored store against it before promoting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrokerManifest {
    pub version: u32,
    pub operation_id: Uuid,
    /// The source broker's `server_name`, when it had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_name: Option<String>,
    /// Bytes and SHA-256 of the encrypted archive as it travels.
    pub archive_size: u64,
    pub archive_sha256: String,
    /// Bytes and SHA-256 of the plain store archive inside it.
    pub store_size: u64,
    pub store_sha256: String,
    /// Every stream of the store with its durable consumers, sorted.
    pub streams: Vec<StreamManifest>,
}

impl BrokerManifest {
    /// # Errors
    ///
    /// [`HubSwitchError::InvalidState`] for another version, a digest that is not SHA-256 hex, or a bad name.
    pub fn validate(&self) -> Result<(), HubSwitchError> {
        let names_ok = self.streams.iter().all(|s| {
            [&s.account, &s.stream]
                .into_iter()
                .chain(&s.consumers)
                .all(|n| !n.is_empty() && !n.contains(['/', '\0']) && n != "." && n != "..")
        });
        if self.version != MANIFEST_VERSION
            || !is_sha256_hex(&self.archive_sha256)
            || !is_sha256_hex(&self.store_sha256)
            || !names_ok
            || self
                .server_name
                .as_deref()
                .is_some_and(|n| !valid_server_name(n))
        {
            return Err(HubSwitchError::InvalidState);
        }
        Ok(())
    }
}

fn check_window(from: DateTime<Utc>, deadline: DateTime<Utc>) -> Result<(), HubSwitchError> {
    if deadline <= from {
        return Err(HubSwitchError::DeadlinePassed);
    }
    if deadline - from > Duration::seconds(MAX_SWITCH_WINDOW_SECONDS) {
        return Err(HubSwitchError::DeadlineTooFar);
    }
    Ok(())
}

/// Whether `step_id` is 1-128 ASCII letters, digits, `.`, `_`, `-` or `:`.
pub fn valid_step_id(step_id: &str) -> bool {
    !step_id.is_empty()
        && step_id.len() <= MAX_STEP_ID_LEN
        && step_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':'))
}

/// Where a staged switch stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HubSwitchPhase {
    /// Persisted with the prior endpoints; nothing switched yet.
    Prepared,
    /// Switched to the destination; awaiting confirmation before the deadline.
    Switched,
    /// Confirmed: the destination stays. Final.
    Confirmed,
    /// Back on the prior endpoints. Final.
    RolledBack,
}

impl HubSwitchPhase {
    /// Whether the switch still awaits an outcome.
    pub fn is_active(self) -> bool {
        matches!(self, Self::Prepared | Self::Switched)
    }
}

/// Why a switch rolled back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RollbackReason {
    /// The deadline passed without confirmation.
    DeadlineExpired,
    /// The wall clock went back behind a time already observed, so the deadline cannot be trusted.
    ClockUncertain,
    /// The broker could not be reached on the destination.
    BrokerUnreachable,
    /// The Hub ordered the rollback.
    Requested,
    /// Applying the destination endpoints failed.
    ApplyFailed,
}

/// Whether a persisted switch is still authorized at a given time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Permission {
    Valid,
    Expired,
    ClockUncertain,
}

impl Permission {
    /// The rollback reason of a permission that ended, `None` while valid.
    pub fn rollback_reason(self) -> Option<RollbackReason> {
        match self {
            Self::Valid => None,
            Self::Expired => Some(RollbackReason::DeadlineExpired),
            Self::ClockUncertain => Some(RollbackReason::ClockUncertain),
        }
    }
}

/// The Orbit Agent's persisted staged switch: the authorization, the prior known-good endpoints and the phase.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HubSwitchState {
    pub version: u32,
    pub prepare: HubSwitchPrepare,
    /// The endpoints in effect when the switch was prepared; a rollback restores them.
    pub prior: HubEndpoints,
    pub phase: HubSwitchPhase,
    pub prepared_at: DateTime<Utc>,
    /// The latest wall-clock time the Orbit Agent observed while the switch was persisted.
    pub observed_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollback_reason: Option<RollbackReason>,
    /// The WireGuard interface files of both sides, when the switch moves the tunnel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wireguard: Option<WireGuardPlan>,
}

impl HubSwitchState {
    /// A switch prepared at `now` from `prior`.
    pub fn new(prepare: HubSwitchPrepare, prior: HubEndpoints, now: DateTime<Utc>) -> Self {
        Self {
            version: STATE_VERSION,
            prepare,
            prior,
            phase: HubSwitchPhase::Prepared,
            prepared_at: now,
            observed_at: now,
            rollback_reason: None,
            wireguard: None,
        }
    }

    /// Checks a state read back from storage.
    ///
    /// # Errors
    ///
    /// [`HubSwitchError::UnsupportedVersion`], a shape error, or [`HubSwitchError::InvalidState`].
    pub fn validate(&self) -> Result<(), HubSwitchError> {
        if self.version != STATE_VERSION {
            return Err(HubSwitchError::UnsupportedVersion(self.version));
        }
        self.prepare.validate_shape()?;
        self.prior.validate()?;
        check_window(self.prepared_at, self.prepare.deadline)
            .map_err(|_| HubSwitchError::InvalidState)?;
        let reason_matches =
            self.rollback_reason.is_some() == (self.phase == HubSwitchPhase::RolledBack);
        if self.observed_at < self.prepared_at || !reason_matches {
            return Err(HubSwitchError::InvalidState);
        }
        match &self.wireguard {
            Some(plan) => plan.validate(),
            None if self.prepare.moves_wireguard() => Err(HubSwitchError::InvalidState),
            None => Ok(()),
        }
    }

    /// The step this switch is bound to.
    pub fn step(&self) -> HubSwitchStep {
        self.prepare.step()
    }

    /// Whether the switch still awaits an outcome.
    pub fn is_active(&self) -> bool {
        self.phase.is_active()
    }

    /// The one configuration in effect for this phase: the destination once switched or confirmed, otherwise the
    /// prior endpoints.
    pub fn effective(&self) -> &HubEndpoints {
        match self.phase {
            HubSwitchPhase::Switched | HubSwitchPhase::Confirmed => &self.prepare.destination,
            HubSwitchPhase::Prepared | HubSwitchPhase::RolledBack => &self.prior,
        }
    }

    /// Whether `step` is the step this switch is bound to.
    ///
    /// # Errors
    ///
    /// [`HubSwitchError::OperationMismatch`] or [`HubSwitchError::StepMismatch`].
    pub fn check_step(&self, step: &HubSwitchStep) -> Result<(), HubSwitchError> {
        if step.operation_id != self.prepare.operation_id {
            return Err(HubSwitchError::OperationMismatch);
        }
        if step.step_id != self.prepare.step_id {
            return Err(HubSwitchError::StepMismatch);
        }
        Ok(())
    }

    /// Whether the switch is authorized at `now`. A clock behind the latest observed time is uncertain and ends
    /// permission, as does reaching the deadline; neither ever extends it.
    pub fn permission(&self, now: DateTime<Utc>) -> Permission {
        if now < self.observed_at {
            Permission::ClockUncertain
        } else if now >= self.prepare.deadline {
            Permission::Expired
        } else {
            Permission::Valid
        }
    }

    /// Records `now` as observed when it is later than the latest observed time.
    pub fn observe(&mut self, now: DateTime<Utc>) {
        self.observed_at = self.observed_at.max(now);
    }
}

/// Why a staged switch request was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HubSwitchError {
    InvalidStep,
    InvalidEndpoints(&'static str),
    DeadlinePassed,
    DeadlineTooFar,
    UnsupportedVersion(u32),
    InvalidState,
    /// No staged switch is persisted.
    NotPrepared,
    /// Another Operation's switch is persisted (and active, for a prepare).
    OperationMismatch,
    /// Another step of the Operation is persisted (and active, for a prepare).
    StepMismatch,
    /// The same step was replayed with a different payload.
    ConflictingReplay,
    /// The switch has not happened yet, so it cannot be confirmed.
    NotSwitched,
    /// The switch rolled back; it can no longer switch or be confirmed.
    RolledBack(RollbackReason),
    /// The switch was confirmed; it can no longer roll back.
    AlreadyConfirmed,
}

impl fmt::Display for HubSwitchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidStep => write!(
                f,
                "step_id must be 1-{MAX_STEP_ID_LEN} of A-Z a-z 0-9 . _ - :"
            ),
            Self::InvalidEndpoints(field) => write!(f, "invalid hub endpoint field {field}"),
            Self::DeadlinePassed => f.write_str("the switch deadline has passed"),
            Self::DeadlineTooFar => write!(
                f,
                "the switch deadline is more than {MAX_SWITCH_WINDOW_SECONDS} seconds away"
            ),
            Self::UnsupportedVersion(v) => write!(f, "unsupported hub switch state version {v}"),
            Self::InvalidState => f.write_str("the persisted hub switch state is inconsistent"),
            Self::NotPrepared => f.write_str("no hub switch is prepared"),
            Self::OperationMismatch => f.write_str("the hub switch belongs to another operation"),
            Self::StepMismatch => f.write_str("the hub switch belongs to another step"),
            Self::ConflictingReplay => {
                f.write_str("the hub switch step was replayed with a different payload")
            }
            Self::NotSwitched => f.write_str("the hub switch has not switched yet"),
            Self::RolledBack(reason) => write!(f, "the hub switch rolled back ({reason:?})"),
            Self::AlreadyConfirmed => f.write_str("the hub switch is already confirmed"),
        }
    }
}

impl std::error::Error for HubSwitchError {}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

    fn at(seconds: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000 + seconds, 0).unwrap()
    }

    fn prepare() -> HubSwitchPrepare {
        HubSwitchPrepare {
            operation_id: Uuid::from_u128(7),
            step_id: "switch-nats".into(),
            destination: HubEndpoints {
                nats_url: "nats://10.9.0.2:4222".into(),
                vpn_hub_endpoint: Some("203.0.113.5:51820".into()),
                vpn_hub_public_key: Some(KEY.into()),
            },
            deadline: at(600),
            wireguard_hub: None,
        }
    }

    fn plan() -> WireGuardPlan {
        WireGuardPlan {
            interface: "orbit".into(),
            prior: WireGuardConfig {
                config: Some("[Interface]\n".into()),
                forwarding: false,
            },
            destination: WireGuardConfig {
                config: Some("[Interface]\n".into()),
                forwarding: false,
            },
        }
    }

    fn state(prior: HubEndpoints) -> HubSwitchState {
        let mut state = HubSwitchState::new(prepare(), prior, at(0));
        state.wireguard = Some(plan());
        state
    }

    fn hub_plan() -> WireGuardHubPlan {
        WireGuardHubPlan {
            address: "10.6.0.1/24".into(),
            listen_port: 51820,
            peers: vec![WireGuardHubPeer {
                name: "beast".into(),
                public_key: KEY.into(),
                address: "10.6.0.5".parse().unwrap(),
            }],
        }
    }

    /// Hubs and Orbit Agents of other versions read and write exactly this, and a saved switch outlives an update.
    #[test]
    fn hub_switch_wire_is_fixed_and_names_no_bus_or_hub_address() {
        let step = serde_json::json!({
            "operation_id": "00000000-0000-0000-0000-000000000007",
            "step_id": "switch-nats",
        });
        let mut broker = step.clone();
        broker["destination"] = serde_json::json!({"nats_url": "nats://10.9.0.2:4222"});
        broker["deadline"] = "2027-01-15T08:10:00Z".into();
        let mut vpn = broker.clone();
        vpn["destination"]["vpn_hub_endpoint"] = "203.0.113.5:51820".into();
        vpn["destination"]["vpn_hub_public_key"] = KEY.into();
        for (wire, moves_wireguard) in [(&broker, false), (&vpn, true)] {
            let read: HubSwitchPrepare = serde_json::from_value(wire.clone()).unwrap();
            read.validate(at(0)).unwrap();
            assert_eq!(read.deadline, at(600));
            assert_eq!(read.moves_wireguard(), moves_wireguard);
            assert_eq!(serde_json::to_value(&read).unwrap(), *wire);
            assert_eq!(serde_json::to_value(read.step()).unwrap(), step);
        }
        for address in ["bus_endpoints", "bus_url", "hub_url", "http_url"] {
            let mut other = broker.clone();
            other["destination"][address] = "10.9.0.2:4470".into();
            assert!(
                serde_json::from_value::<HubSwitchPrepare>(other).is_err(),
                "{address}"
            );
        }
        let saved = HubSwitchState::new(
            serde_json::from_value(broker.clone()).unwrap(),
            HubEndpoints::nats("nats://10.9.0.1:4222"),
            at(0),
        );
        assert_eq!(
            serde_json::to_value(&saved).unwrap(),
            serde_json::json!({
                "version": 1,
                "prepare": broker,
                "prior": {"nats_url": "nats://10.9.0.1:4222"},
                "phase": "prepared",
                "prepared_at": "2027-01-15T08:00:00Z",
                "observed_at": "2027-01-15T08:00:00Z",
            })
        );
    }

    #[test]
    fn hub_switch_prepare_validates_shape_and_deadline() {
        let p = prepare();
        p.validate(at(0)).unwrap();
        assert_eq!(p.validate(at(600)), Err(HubSwitchError::DeadlinePassed));
        assert_eq!(
            p.validate(at(600 - MAX_SWITCH_WINDOW_SECONDS - 1)),
            Err(HubSwitchError::DeadlineTooFar)
        );
        for bad in ["", "a b", "x/y", &"s".repeat(129)] {
            let p = HubSwitchPrepare {
                step_id: bad.into(),
                ..prepare()
            };
            assert_eq!(
                p.validate(at(0)),
                Err(HubSwitchError::InvalidStep),
                "{bad:?}"
            );
        }
        for (endpoints, field) in [
            (HubEndpoints::nats("http://x:1"), "nats_url"),
            (HubEndpoints::nats("nats://"), "nats_url"),
            (HubEndpoints::nats("nats://a b"), "nats_url"),
            (
                HubEndpoints {
                    vpn_hub_endpoint: Some("h:1".into()),
                    ..HubEndpoints::nats("nats://a")
                },
                "vpn_hub",
            ),
            (
                HubEndpoints {
                    vpn_hub_endpoint: Some("h".into()),
                    vpn_hub_public_key: Some(KEY.into()),
                    ..HubEndpoints::nats("nats://a")
                },
                "vpn_hub_endpoint",
            ),
            (
                HubEndpoints {
                    vpn_hub_endpoint: Some("h:1".into()),
                    vpn_hub_public_key: Some("short".into()),
                    ..HubEndpoints::nats("nats://a")
                },
                "vpn_hub_public_key",
            ),
        ] {
            assert_eq!(
                endpoints.validate(),
                Err(HubSwitchError::InvalidEndpoints(field))
            );
        }
        HubEndpoints::nats("tls://nats.internal:4222")
            .validate()
            .unwrap();
    }

    #[test]
    fn hub_switch_state_effective_follows_phase() {
        let prior = HubEndpoints::nats("nats://10.9.0.1:4222");
        let mut state = state(prior.clone());
        state.validate().unwrap();
        assert!(state.is_active());
        assert_eq!(state.effective(), &prior);
        state.phase = HubSwitchPhase::Switched;
        assert_eq!(state.effective(), &prepare().destination);
        state.phase = HubSwitchPhase::Confirmed;
        assert!(!state.is_active());
        assert_eq!(state.effective(), &prepare().destination);
        state.phase = HubSwitchPhase::RolledBack;
        state.rollback_reason = Some(RollbackReason::Requested);
        state.validate().unwrap();
        assert_eq!(state.effective(), &prior);
    }

    #[test]
    fn hub_switch_permission_never_extends() {
        let mut state = HubSwitchState::new(prepare(), HubEndpoints::nats("nats://a"), at(0));
        assert_eq!(state.permission(at(599)), Permission::Valid);
        assert_eq!(state.permission(at(600)), Permission::Expired);
        state.observe(at(100));
        state.observe(at(50));
        assert_eq!(state.observed_at, at(100));
        assert_eq!(state.permission(at(99)), Permission::ClockUncertain);
        assert_eq!(
            Permission::ClockUncertain.rollback_reason(),
            Some(RollbackReason::ClockUncertain)
        );
    }

    #[test]
    fn hub_switch_step_mismatch_is_typed() {
        let state = HubSwitchState::new(prepare(), HubEndpoints::nats("nats://a"), at(0));
        state.check_step(&prepare().step()).unwrap();
        let other_op = HubSwitchStep {
            operation_id: Uuid::from_u128(8),
            ..prepare().step()
        };
        assert_eq!(
            state.check_step(&other_op),
            Err(HubSwitchError::OperationMismatch)
        );
        let other_step = HubSwitchStep {
            step_id: "other".into(),
            ..prepare().step()
        };
        assert_eq!(
            state.check_step(&other_step),
            Err(HubSwitchError::StepMismatch)
        );
    }

    #[test]
    fn hub_switch_state_round_trips_and_rejects_inconsistency() {
        let state = state(HubEndpoints::nats("nats://a"));
        let json = serde_json::to_string(&state).unwrap();
        let back: HubSwitchState = serde_json::from_str(&json).unwrap();
        assert_eq!(back, state);
        let mut bad = state.clone();
        bad.version = 2;
        assert_eq!(bad.validate(), Err(HubSwitchError::UnsupportedVersion(2)));
        let mut bad = state.clone();
        bad.prepare.deadline = at(MAX_SWITCH_WINDOW_SECONDS + 1);
        assert_eq!(bad.validate(), Err(HubSwitchError::InvalidState));
        let mut bad = state.clone();
        bad.rollback_reason = Some(RollbackReason::Requested);
        assert_eq!(bad.validate(), Err(HubSwitchError::InvalidState));
        let mut bad = state;
        bad.observed_at = at(-1);
        assert_eq!(bad.validate(), Err(HubSwitchError::InvalidState));
        assert!(
            serde_json::from_str::<HubSwitchState>(
                &json.replace("\"version\"", "\"extra\":1,\"version\"")
            )
            .is_err()
        );
    }

    #[test]
    fn hub_switch_wireguard_hub_plan_is_typed_and_exclusive_with_a_peer_move() {
        let staged = HubSwitchPrepare {
            destination: HubEndpoints::nats("nats://10.9.0.1:4222"),
            wireguard_hub: Some(hub_plan()),
            ..prepare()
        };
        staged.validate(at(0)).unwrap();
        assert!(staged.moves_wireguard());
        let json = serde_json::to_value(&staged).unwrap();
        assert_eq!(json["wireguard_hub"]["listen_port"], 51820);
        assert_eq!(
            serde_json::from_value::<HubSwitchPrepare>(json).unwrap(),
            staged
        );
        // A NATS-only prepare serializes without the field, as before.
        let nats_only = HubSwitchPrepare {
            destination: HubEndpoints::nats("nats://10.9.0.2:4222"),
            ..prepare()
        };
        assert!(!nats_only.moves_wireguard());
        assert!(
            !serde_json::to_string(&nats_only)
                .unwrap()
                .contains("wireguard")
        );

        let both = HubSwitchPrepare {
            wireguard_hub: Some(hub_plan()),
            ..prepare()
        };
        assert_eq!(
            both.validate(at(0)),
            Err(HubSwitchError::InvalidEndpoints("wireguard_hub"))
        );
        for (plan, field) in [
            (
                WireGuardHubPlan {
                    address: "10.6.0.1".into(),
                    ..hub_plan()
                },
                "wireguard_hub.address",
            ),
            (
                WireGuardHubPlan {
                    listen_port: 0,
                    ..hub_plan()
                },
                "wireguard_hub.listen_port",
            ),
            (
                WireGuardHubPlan {
                    peers: vec![WireGuardHubPeer {
                        public_key: "short".into(),
                        ..hub_plan().peers[0].clone()
                    }],
                    ..hub_plan()
                },
                "wireguard_hub.peers.public_key",
            ),
        ] {
            assert_eq!(
                plan.validate(),
                Err(HubSwitchError::InvalidEndpoints(field))
            );
        }
    }

    #[test]
    fn hub_switch_state_moving_wireguard_needs_its_recovery_plan() {
        let mut bare = HubSwitchState::new(prepare(), HubEndpoints::nats("nats://a"), at(0));
        assert_eq!(bare.validate(), Err(HubSwitchError::InvalidState));
        bare.wireguard = Some(WireGuardPlan {
            destination: WireGuardConfig {
                config: None,
                forwarding: false,
            },
            ..plan()
        });
        assert_eq!(bare.validate(), Err(HubSwitchError::InvalidState));
        bare.wireguard = Some(WireGuardPlan {
            interface: "a/b".into(),
            ..plan()
        });
        assert_eq!(bare.validate(), Err(HubSwitchError::InvalidState));
        // A VPN-only switch keeps the NATS broker: the same URL on both sides is valid.
        let vpn_only = HubSwitchPrepare {
            destination: HubEndpoints {
                nats_url: "nats://a".into(),
                ..prepare().destination
            },
            ..prepare()
        };
        let mut state = HubSwitchState::new(vpn_only, HubEndpoints::nats("nats://a"), at(0));
        state.wireguard = Some(plan());
        state.validate().unwrap();
        assert_eq!(state.prepare.destination.nats_url, state.prior.nats_url);
    }

    fn handoff_stage(side: BrokerHandoffSide) -> BrokerHandoffStage {
        BrokerHandoffStage {
            operation_id: Uuid::from_u128(7),
            step_id: "relocate-nats:stage".into(),
            key: HandoffKey::new(KEY),
            deadline: at(600),
            side,
        }
    }

    #[test]
    fn hub_switch_broker_handoff_stage_is_typed_bound_and_never_shows_its_key() {
        let source = handoff_stage(BrokerHandoffSide::Source {
            listen: "10.6.0.1:4290".parse().unwrap(),
            puller: "10.6.0.5".parse().unwrap(),
        });
        source.validate(at(0)).unwrap();
        assert_eq!(
            source.validate(at(600)),
            Err(HubSwitchError::DeadlinePassed)
        );
        assert_eq!(*source.key.bytes().unwrap(), [0u8; 32]);
        assert!(!format!("{source:?}").contains(KEY));
        let json = serde_json::to_value(&source).unwrap();
        assert_eq!(json["side"]["source"]["puller"], "10.6.0.5");
        assert_eq!(json["key"], KEY);
        assert_eq!(
            serde_json::from_value::<BrokerHandoffStage>(json).unwrap(),
            source
        );

        let destination = handoff_stage(BrokerHandoffSide::Destination {
            source: "10.6.0.1:4290".parse().unwrap(),
            certificate_sha256: "a".repeat(64),
        });
        destination.validate(at(0)).unwrap();
        for (bad, field) in [
            (
                handoff_stage(BrokerHandoffSide::Destination {
                    source: "10.6.0.1:4290".parse().unwrap(),
                    certificate_sha256: "A".repeat(64),
                }),
                "side.destination.certificate_sha256",
            ),
            (
                handoff_stage(BrokerHandoffSide::Source {
                    listen: "0.0.0.0:4290".parse().unwrap(),
                    puller: "10.6.0.5".parse().unwrap(),
                }),
                "side.source.listen",
            ),
            (
                BrokerHandoffStage {
                    key: HandoffKey::new("c2hvcnQ="),
                    ..destination.clone()
                },
                "key",
            ),
        ] {
            assert_eq!(
                bad.validate(at(0)),
                Err(HubSwitchError::InvalidEndpoints(field))
            );
        }
        let step = BrokerHandoffStep {
            operation_id: Uuid::from_u128(7),
            step_id: "fence".into(),
        };
        step.validate().unwrap();
        assert!(
            serde_json::from_str::<BrokerHandoffStep>(
                r#"{"operation_id":"00000000-0000-0000-0000-000000000007","step_id":"x","wireguard":true}"#
            )
            .is_err()
        );
    }

    #[test]
    fn hub_switch_broker_manifest_checks_digests_and_names() {
        let manifest = BrokerManifest {
            version: MANIFEST_VERSION,
            operation_id: Uuid::from_u128(7),
            server_name: Some("hub-broker".into()),
            archive_size: 10,
            archive_sha256: "b".repeat(64),
            store_size: 8,
            store_sha256: "c".repeat(64),
            streams: vec![StreamManifest {
                account: "ORBIT".into(),
                stream: "ORDERS".into(),
                consumers: vec!["node-a".into()],
            }],
        };
        manifest.validate().unwrap();
        let mut bad = manifest.clone();
        bad.streams[0].consumers.push("../x".into());
        bad.streams[0].consumers.push("..".into());
        assert_eq!(bad.validate(), Err(HubSwitchError::InvalidState));
        let mut bad = manifest;
        bad.store_sha256 = "short".into();
        assert_eq!(bad.validate(), Err(HubSwitchError::InvalidState));
    }

    #[test]
    fn hub_switch_retirement_is_operation_bound() {
        let ok = HubRetirement {
            operation_id: Uuid::from_u128(7),
            step_id: "fence-source".into(),
        };
        ok.validate().unwrap();
        let bad = HubRetirement {
            step_id: "a b".into(),
            ..ok
        };
        assert_eq!(bad.validate(), Err(HubSwitchError::InvalidStep));
        assert!(
            serde_json::from_str::<HubRetirement>(
                r#"{"operation_id":"00000000-0000-0000-0000-000000000007","step_id":"x","dns":true}"#
            )
            .is_err()
        );
    }
}
