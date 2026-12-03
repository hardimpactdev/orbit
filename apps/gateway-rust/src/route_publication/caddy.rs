//! Whole-Node Caddy capture from prepared admission facts.
mod routes;
#[cfg(test)]
mod tests;
pub mod tracking;

use std::{borrow::Cow, net::Ipv4Addr};

use laravel::db::AnyTransaction;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    CaddyListener, CaddyNode, CaddySite,
    certificates::{CertificateMarkers, RoleCertificate, RoleCertificatePlan},
    ensure_available, render_caddy,
};
use crate::route_engine::invalid;

pub use routes::{ActivationOrigin, RouteSite, WebSocketAttachment};

const BIND: &str = "__ORBIT_APP_BIND__";
const ROOT_CA: &str = "/usr/local/share/ca-certificates/orbit-managed-root-ca.crt";

#[derive(Clone, Copy, Deserialize)]
pub struct GatewaySite<'a> {
    pub hostname: &'a str,
    pub checkout: &'a str,
    pub web_root: &'a str,
    pub prepared: bool,
}

#[derive(Deserialize)]
pub struct MetricsSite<'a> {
    pub upstream: Ipv4Addr,
    pub gateway_checkout: &'a str,
    pub prepared: bool,
}

#[derive(Clone, Copy, Deserialize)]
pub struct WebSocketSite {
    pub port: u16,
    pub gateway_address: Option<std::net::IpAddr>,
}

/// Qualified site sources in PHP source order. The caller supplies committed or projected topology,
/// including already-qualified extension contributions. All sites on the Node are rendered together.
#[derive(Clone, Copy, Default)]
pub struct Catalog<'a> {
    pub gateway: Option<GatewaySite<'a>>,
    pub metrics: &'a [MetricsSite<'a>],
    pub service_metrics: Option<Ipv4Addr>,
    pub routes: &'a [RouteSite],
    pub websocket: Option<WebSocketSite>,
    pub analytics: bool,
    pub activation: Option<ActivationOrigin<'a>>,
    pub contributions: &'a [CaddySite<'a>],
}

struct Site<'a> {
    source: &'static str,
    name: String,
    hosts: Vec<Cow<'a, str>>,
    port: u16,
    body: String,
    unix_socket: Option<&'a str>,
    listener: CaddyListener,
}

impl<'a> Site<'a> {
    fn new(
        source: &'static str,
        name: impl Into<String>,
        host: impl Into<Cow<'a, str>>,
        port: u16,
        body: String,
        listener: CaddyListener,
    ) -> Self {
        Self {
            source,
            name: name.into(),
            hosts: vec![host.into()],
            port,
            body,
            unix_socket: None,
            listener,
        }
    }

    fn descriptor<'b>(&'b self, hosts: &'b [&'b str]) -> CaddySite<'b> {
        CaddySite {
            source: self.source,
            name: &self.name,
            hosts,
            port: self.port,
            body: &self.body,
            bind_placeholder: Some(BIND),
            unix_sockets: self.unix_socket.as_slice(),
            listener: self.listener,
        }
    }
}

/// Render using the same marker snapshot before and after a role publication.
/// The prospective view can add or withdraw a role certificate without changing stored readiness.
pub fn render_catalog(
    node: &CaddyNode<'_>,
    catalog: &Catalog<'_>,
    certificates: &CertificateMarkers,
) -> laravel::Result<Value> {
    if catalog
        .routes
        .iter()
        .any(|site| site.node_id != certificates.node_id() || site.scope.is_empty())
    {
        return Err(invalid("caddy.input_invalid"));
    }
    let wireguard = || {
        node.wireguard
            .ok_or_else(|| invalid("caddy.listen_unavailable"))
    };
    let mut sites = Vec::new();
    if let Some(gateway) = &catalog.gateway {
        sites.push(gateway_site(gateway, wireguard()?));
    }
    if certificates.published(RoleCertificate::Metrics) {
        for metrics in catalog.metrics {
            sites.push(metrics_site(metrics, wireguard()?)?);
        }
    }
    if let Some(scraper) = catalog.service_metrics {
        sites.push(service_metrics_site(wireguard()?, scraper));
    }
    sites.extend(routes::sites(catalog.routes, catalog.activation));
    if certificates.published(RoleCertificate::WebSocket)
        && let Some(websocket) = catalog.websocket
    {
        sites.extend([443, 8443].map(|listen| websocket_site(websocket, listen)));
    }
    if certificates.published(RoleCertificate::Analytics) && catalog.analytics {
        sites.push(analytics_site(wireguard()?));
    }
    let hosts: Vec<Vec<&str>> = sites
        .iter()
        .map(|site| site.hosts.iter().map(Cow::as_ref).collect())
        .collect();
    let descriptors: Vec<_> = sites
        .iter()
        .zip(&hosts)
        .map(|(site, hosts)| site.descriptor(hosts))
        .chain(catalog.contributions.iter().copied())
        .collect();
    render_caddy(node, &descriptors)
}

/// Capture listener bytes and metadata through the caller's admission transaction.
/// Hold acquisition remains with the operation that will publish the captured file.
pub async fn capture_catalog(
    tx: &mut AnyTransaction<'_>,
    node_id: i64,
    node: &CaddyNode<'_>,
    catalog: &Catalog<'_>,
    prospective: Option<&RoleCertificatePlan>,
) -> laravel::Result<Value> {
    ensure_available(tx, node_id).await?;
    let stored = CertificateMarkers::capture(tx, node_id).await?;
    let view = match prospective {
        Some(plan) => stored.prospective(plan),
        None => stored,
    };
    render_catalog(node, catalog, &view)
}

/// Capture the Caddy portion of a withdrawal and its guard from one marker
/// snapshot. The route admission supplies both whole-Node catalogs.
pub async fn capture_withdrawal(
    tx: &mut AnyTransaction<'_>,
    node_id: i64,
    node: &CaddyNode<'_>,
    before: &Catalog<'_>,
    after: &Catalog<'_>,
) -> laravel::Result<(Value, Value)> {
    ensure_available(tx, node_id).await?;
    let certificates = CertificateMarkers::capture(tx, node_id).await?;
    let before = render_catalog(node, before, &certificates)?;
    let after = render_catalog(node, after, &certificates)?;
    let (previous, digest) = super::validate_caddy_snapshot(&before)?;
    let (desired, _) = super::validate_caddy_snapshot(&after)?;
    Ok((
        json!({"from_sha256":digest,"content":desired}),
        json!({"caddy":digest,"caddy_content":previous}),
    ))
}

fn gateway_site<'a>(input: &GatewaySite<'a>, address: Ipv4Addr) -> Site<'a> {
    let GatewaySite {
        hostname,
        checkout,
        web_root,
        prepared,
    } = *input;
    let handlers = if prepared {
        format!("    import /etc/caddy/orbit-gateway-handlers.caddy {address}")
    } else {
        format!(
            r#"
    @gateway path /api/* /mcp /mcp/* /up /.well-known/* /horizon /horizon/*
    handle @gateway {{
        root * {checkout}/public
        php_fastcgi unix//run/php/orbit-gateway.sock {{
            resolve_root_symlink
            dial_timeout 10s
            read_timeout 600s
            write_timeout 600s
            flush_interval 1ms
        }}
    }}

    handle /vendor/horizon-new-dawn/* {{
        root * {checkout}/public
        file_server
    }}

    handle_path /grafana/* {{
        forward_auth unix//run/php/orbit-gateway.sock {{
            uri /index.php
            transport fastcgi {{
                root {checkout}/public
                resolve_root_symlink
                split .php
                env REQUEST_URI /api/v1/metrics/grafana/authorize
                env REMOTE_ADDR {{remote_host}}
            }}
        }}
        reverse_proxy https://{address} {{
            header_up Host metrics.orbit
            transport http {{
                tls_server_name metrics.orbit
                tls_trusted_ca_certs /etc/caddy/orbit-cert-current/root-ca.pem
            }}
        }}
    }}

    handle /assets/* {{
        root * {web_root}/current
        @asset file
        header @asset Cache-Control "public, max-age=31536000, immutable"
        @missing not file
        header @missing Cache-Control "no-cache"
        file_server
    }}

    handle {{
        root * {web_root}/current
        header Cache-Control "no-cache"
        try_files {{path}} /index.html
        file_server
    }}"#
        )
    };
    let body = format!(
        "{hostname}, {address} {{\n    bind {address}\n    tls /etc/caddy/orbit-cert-current/gateway.pem /etc/caddy/orbit-cert-current/gateway.key\n    encode zstd gzip\n{handlers}\n}}"
    );
    let mut site = Site::new(
        "gateway",
        hostname,
        hostname,
        443,
        body,
        CaddyListener::WireGuard,
    );
    site.hosts.push(address.to_string().into());
    site
}

fn metrics_site(input: &MetricsSite<'_>, address: Ipv4Addr) -> laravel::Result<Site<'static>> {
    let MetricsSite {
        upstream,
        gateway_checkout,
        prepared,
    } = *input;
    if !gateway_checkout.starts_with('/') || gateway_checkout.contains(['\0', '\n', '\r', '{', '}'])
    {
        return Err(invalid("caddy.input_invalid"));
    }
    let auth = if prepared {
        format!(
            "import /etc/caddy/orbit-gateway-modes/metrics-auth.caddy {gateway_checkout}/public"
        )
    } else {
        format!(
            "forward_auth unix//run/php/orbit-gateway.sock {{\n    uri /index.php\n    transport fastcgi {{\n      root {gateway_checkout}/public\n      resolve_root_symlink\n      split .php\n      env REQUEST_URI /api/v1/metrics/grafana/authorize\n      env REMOTE_ADDR {{remote_host}}\n    }}\n  }}"
        )
    };
    let body = format!(
        "# Managed by Orbit: metrics\n# Orbit Metrics authorization: 1\nmetrics.orbit {{\n  bind {address}\n  tls /etc/caddy/orbit-metrics-cert-current/metrics.pem /etc/caddy/orbit-metrics-cert-current/metrics.key\n  {auth}\n  reverse_proxy http://{upstream}:3000\n}}"
    );
    Ok(Site::new(
        "metrics",
        "metrics.orbit",
        "metrics.orbit",
        443,
        body,
        CaddyListener::WireGuard,
    ))
}

fn service_metrics_site(address: Ipv4Addr, metrics: Ipv4Addr) -> Site<'static> {
    let body = format!(
        r#"# Managed by Orbit: service-metrics
http://{address}:9103 {{
    bind {address}
    @scraper remote_ip {metrics}
    handle @scraper {{
        metrics /metrics
    }}
    respond 403
}}"#
    );
    Site::new(
        "service-metrics",
        "scrape",
        address.to_string(),
        9103,
        body,
        CaddyListener::WireGuard,
    )
}

fn websocket_site(input: WebSocketSite, listen: u16) -> Site<'static> {
    let WebSocketSite {
        port,
        gateway_address,
    } = input;
    let host = if listen == 443 {
        "reverb.orbit".to_owned()
    } else {
        format!("reverb.orbit:{listen}")
    };
    let allowed = gateway_address.map_or_else(String::new, |address| {
        format!("\n        @gateway remote_ip {address}\n        handle @gateway {{\n            reverse_proxy 127.0.0.1:{port}\n        }}")
    });
    let body = format!(
        r#"# Managed by Orbit: websocket
{host} {{
    bind {BIND}
    tls /etc/caddy/orbit-websocket-cert-current/reverb.pem /etc/caddy/orbit-websocket-cert-current/reverb.key
    handle /internal/* {{{allowed}
        respond 403
    }}
    handle {{
        reverse_proxy 127.0.0.1:{port}
    }}
}}"#
    );
    Site::new(
        "websocket",
        host,
        "reverb.orbit",
        listen,
        body,
        CaddyListener::WireGuard,
    )
}

fn analytics_site(address: Ipv4Addr) -> Site<'static> {
    let body = format!(
        r#"# Managed by Orbit: analytics
analytics.orbit {{
    bind {BIND}
    tls /etc/caddy/orbit-analytics-cert-current/analytics.pem /etc/caddy/orbit-analytics-cert-current/analytics.key
    reverse_proxy {address}:8000
}}"#
    );
    Site::new(
        "analytics",
        "analytics.orbit",
        "analytics.orbit",
        443,
        body,
        CaddyListener::WireGuard,
    )
}
