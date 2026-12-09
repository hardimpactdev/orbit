//! Reads the metrics of managed web servers without exposing their admin endpoints.

use std::{net::Ipv4Addr, sync::Arc, time::Duration};

use orbit_proto::rpc::{FRANKENPHP_METRICS_PORT, WEB_METRICS_MAX_BYTES, WebMetrics};

use super::{Context, instance, roles};

pub(super) async fn read(ctx: &Arc<Context>, call: WebMetrics) -> Result<String, String> {
    match call {
        WebMetrics::Caddy => {
            let admin = crate::caddy::client::Admin::new(roles::caddy::admin_socket(&ctx.roles));
            tokio::time::timeout(Duration::from_secs(5), admin.metrics())
                .await
                .map_err(|error| error.to_string())?
                .map_err(|error| error.to_string())
        }
        WebMetrics::FrankenPhp {
            instance,
            production,
        } => {
            let ctx = Arc::clone(ctx);
            let address =
                tokio::task::spawn_blocking(move || guest_address(&ctx, instance, production))
                    .await
                    .map_err(|error| error.to_string())??;
            guest_metrics(address).await
        }
    }
}

fn guest_address(ctx: &Context, id: u64, production: bool) -> Result<Ipv4Addr, String> {
    let (project, name) = if production {
        instance::live_name(ctx, id)
            .map_err(|error| error.to_string())?
            .ok_or("the Instance has no live release")?
    } else {
        (instance::project(&ctx.roles), instance::container_name(id))
    };
    instance::incus::address(&project, &name)?
        .and_then(|address| address.parse().ok())
        .ok_or_else(|| "the Instance has no IPv4 address".into())
}

async fn guest_metrics(address: Ipv4Addr) -> Result<String, String> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(3))
        .build()
        .map_err(|error| error.to_string())?;
    let mut response = client
        .get(format!(
            "http://{address}:{FRANKENPHP_METRICS_PORT}/metrics"
        ))
        .send()
        .await
        .map_err(|error| error.to_string())?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(format!("FrankenPHP returned HTTP {}", response.status()));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
        if body.len() + chunk.len() > WEB_METRICS_MAX_BYTES {
            return Err("the scrape exceeds the node reply limit".into());
        }
        body.extend_from_slice(&chunk);
    }
    String::from_utf8(body).map_err(|error| error.to_string())
}
