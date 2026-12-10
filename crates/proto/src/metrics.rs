//! Exporter configuration and Caddy scrape targets.

use std::net::Ipv4Addr;

use serde::{Deserialize, Serialize};

pub const NODE_EXPORTER_PORT: u16 = 9100;
pub const CADDY_METRICS_PORT: u16 = 19101;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaddyMetricsListener {
    pub scraper: Ipv4Addr,
    pub port: u16,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ExporterConverge {
    pub wireguard_ip: Ipv4Addr,
    #[serde(default = "node_exporter_port")]
    pub port: u16,
    pub caddy_metrics: Option<CaddyMetricsListener>,
}

const fn node_exporter_port() -> u16 {
    NODE_EXPORTER_PORT
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ExporterConverged {
    pub docker_available: bool,
    pub caddy_metrics_configured: bool,
}

/// The listener and routed Instances Caddy currently serves.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaddyMetricsTargets {
    pub listener: CaddyMetricsListener,
    pub instances: Vec<u64>,
}
