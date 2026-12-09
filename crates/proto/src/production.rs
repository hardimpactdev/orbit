//! Shared production release readiness and capacity measurements.

use serde::{Deserialize, Serialize};

/// The endpoint every production release must serve before it takes traffic.
pub const HEALTH_PATH: &str = "/up";

/// Measurements the Gateway needs before it reserves capacity for a deploy. All fields are bytes.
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
