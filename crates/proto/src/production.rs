//! Shared production release readiness, split-deploy contracts, and capacity measurements.

use std::net::Ipv4Addr;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// The endpoint every production release must serve before it takes traffic.
pub const HEALTH_PATH: &str = "/up";

/// How long a web node admits its split worker to its Incus API. The Hub asks for it once, before the build, so it lasts
/// longer than everything a split deploy's Operation may still do then.
pub const INCUS_PEER_GRANT: Duration = Duration::from_secs(12 * 60 * 60);

/// Which side of a production release a container or action targets.
///
/// Single-node production Instances always use [`ReleaseRole::Combined`]. Split production
/// Instances run [`ReleaseRole::Web`] on `instance.node` (FrankenPHP + public routes, no
/// Processes or Schedules) and [`ReleaseRole::Worker`] on `instance.worker_node` (builds,
/// Processes, Schedules, and any internal LAN-bridged services, no FrankenPHP).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReleaseRole {
    /// Traditional single-node production release serving web, Processes, and Schedules together.
    #[default]
    Combined,
    /// Web half of a split production release (FrankenPHP + Caddy routes only).
    Web,
    /// Worker half of a split production release (builds + Processes + Schedules, no FrankenPHP).
    Worker,
}

/// Internal service kind bridged from a split `worker_node` to its paired web node over the
/// cluster LAN / private peer address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExposedServiceKind {
    /// Inertia Server-Side Rendering HTTP service.
    Ssr,
    /// Laravel Nightwatch ingest agent TCP service.
    Nightwatch,
}

impl ExposedServiceKind {
    /// Stable lowercase wire/device identifier (`"ssr"` or `"nightwatch"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ssr => "ssr",
            Self::Nightwatch => "nightwatch",
        }
    }
}

/// One internal service exposed by a split worker container via an Incus `proxy` device and an
/// optional `/32` private LAN firewall allow rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExposedService {
    /// Whether this service is SSR or Nightwatch.
    pub kind: ExposedServiceKind,
    /// Systemd unit inside the worker container that serves `container_port`.
    pub unit_name: String,
    /// Worker host IPv4 address the Incus `proxy` device listens on.
    pub listen_ip: Ipv4Addr,
    /// Non-colliding worker host TCP port allocated from the active service slot.
    pub host_port: u16,
    /// Loopback TCP port the service listens on inside the worker container.
    pub container_port: u16,
    /// Web node's peer IPv4 address for scoping the worker host's `/32` private LAN firewall rule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_peer_ip: Option<Ipv4Addr>,
}

/// Target Incus HTTPS peer coordinates for pushing the staged web workspace volume from
/// `worker_node` to web `instance.node`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SplitPushTarget {
    /// Target Incus HTTPS base URL (for example `https://10.44.0.12:8444`).
    pub target_base_url: String,
    /// Target Incus project receiving the staged workspace volume.
    pub target_project: String,
    /// Target Incus storage pool receiving the staged workspace volume.
    pub target_pool: String,
    /// PEM-encoded TLS certificate of the target Incus daemon for pinning.
    pub server_cert_pem: String,
    /// Lowercase SHA-256 hex fingerprint of `server_cert_pem`.
    pub server_cert_fingerprint: String,
}

/// Action mode for [`crate::action::INSTANCE_SPLIT_WEB_DEPLOY`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SplitWebAction {
    /// Materialize a fresh candidate web container + CoW workspace volume from the staged snapshot.
    Deploy,
    /// Wake the retained `old` web container in place with zero volume transfer.
    Rollback,
}

/// Coordination phase for [`crate::action::INSTANCE_SPLIT_WORKER_CUTOVER`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SplitCutoverPhase {
    /// Pause timers and non-exposed Processes on the previous live worker while keeping its
    /// exposed SSR/Nightwatch services alive during web switchover.
    QuiescePrevious,
    /// Wake the retained `old` worker container, ensure its proxy devices + firewall rules,
    /// pre-warm its exposed services, and quiesce the current live worker's non-exposed work.
    RollbackPrepare,
    /// Enable and start the candidate worker's full Processes + Schedule timers, promote worker
    /// `inventory.json` and `live` symlink, stop the former live worker, and discard `old-before`.
    ActivateCandidate,
    /// Restore the previous live worker's quiesced work and tear down the aborted candidate.
    AbortCandidate,
    /// Restore, once, the work a transfer's journaled [`Self::QuiescePrevious`] stopped on the retained live worker
    /// while its web release moved to another node.
    RestoreQuiesced,
    /// Settle the grants of the worker's exposed services by the release the web node really serves: those of that release
    /// become permanent, and every other one of the Instance ends. The Hub sends it after every split deploy, rollback and
    /// rebind, and to a node that reports unsettled ones, but only to an agent that announces
    /// [`crate::FIREWALL_GRANTS_CAPABILITY`].
    SettleGrants,
}

/// The params of [`SplitCutoverPhase::SettleGrants`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettleGrants {
    /// Always [`SplitCutoverPhase::SettleGrants`].
    pub phase: SplitCutoverPhase,
    pub instance_id: u64,
    /// The commit the web node serves. None when it serves none.
    pub live: Option<String>,
    /// The web node's address as the worker sees it. A move to another web node that did not finish leaves grants for both,
    /// and the same release.
    pub web_peer: Option<Ipv4Addr>,
}

/// Measurements the Hub needs before it reserves capacity for a deploy. All fields are bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capacity {
    /// The kernel's estimate of memory available for new work.
    pub mem_available: u64,
    /// Total and used space reported by the release pool's storage driver.
    pub pool: Pool,
    /// Preparation's cgroup counters when it holds memory.
    pub preparation: Option<Memory>,
    /// The serving release's cgroup counters when it holds memory.
    pub live: Option<Memory>,
    /// Size recorded when the serving release was built.
    pub live_build_bytes: Option<u64>,
}

/// Byte counts reported by the release pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pool {
    /// Total bytes the storage driver reports for the pool.
    pub total: u64,
    /// Bytes in use according to the storage driver.
    pub used: u64,
}

/// Raw cgroup memory counters for a running or frozen container.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Memory {
    /// The total resident charge, including the file cache.
    pub current: u64,
    /// Active file cache.
    pub active_file: u64,
    /// Inactive file cache.
    pub inactive_file: u64,
    /// The container's bytes in swap.
    pub swap: u64,
}
