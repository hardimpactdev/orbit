//! Standalone HTTP/HTTPS container egress proxy for Orbit nodes.
//!
//! Runs as `orbit-agent proxy --listen <bridge-gw>:3128` in its own systemd unit so agent
//! restarts never interrupt in-flight container downloads. Enforces client CIDR admission,
//! private-TLD blocking, single-resolution global IPv4 validation (blocking all private ranges
//! and all IPv6 at the socket boundary), optional upstream parent proxy chaining, and an
//! extensible in-memory per-Instance domain policy map.

#![forbid(unsafe_code)]

pub mod identity;
mod policy;
mod server;

use std::io;
use std::sync::Arc;

use tokio::net::TcpListener;

pub use policy::{
    ConfigError, DEFAULT_PRIVATE_TLDS, DenyReason, DomainMode, DomainPolicy, Ipv4Cidr, PolicyMap,
    UpstreamProxy, empty_policy_map, is_global_ipv4, is_private_tld, normalize_host,
};
pub use server::{
    Config, DEFAULT_CONNECT_TIMEOUT, DEFAULT_MAX_CONNECTIONS, Dialer, SystemDialer, serve_listener,
};

/// The TCP port `orbit-proxy` listens on at the Instance bridge's gateway address.
pub const PORT: u16 = 3128;

/// The static `NO_PROXY` / `no_proxy` bypass list baked into every container: loopback, the
/// bridge gateway address, and Orbit's private routing TLDs.
pub fn no_proxy(gateway: &str) -> String {
    let mut list = format!("localhost,127.0.0.1,::1,{gateway}");
    for domain in DEFAULT_PRIVATE_TLDS {
        list.push_str(",.");
        list.push_str(domain);
    }
    list
}

/// Binds `config.listen` and serves egress proxy requests until `SIGINT` or `SIGTERM`.
///
/// # Errors
///
/// Returns an [`io::Error`] if binding the listening socket fails.
pub async fn serve(config: Config) -> io::Result<()> {
    let listener = TcpListener::bind(config.listen).await?;
    tracing::info!(
        listen = %config.listen,
        cidr = %config.client_cidr,
        upstream_proxy = ?config.upstream_proxy.as_ref().map(ToString::to_string),
        "orbit-proxy listening"
    );
    serve_listener(listener, config, Arc::new(SystemDialer), shutdown_signal()).await
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut sigterm) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = sigterm.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
