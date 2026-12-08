//! The websocket listener Caddy serves to Instances.

use std::net::Ipv4Addr;

use serde_json::{Value, json};

use super::{Context, roles::access};

/// Reverb's listener for Instances: its host name and the node's private address.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Listener {
    hostname: String,
    address: Ipv4Addr,
}

/// Serves Reverb's listener for Instances through the node's Caddy ([`crate::caddy::Listener`]) and answers its
/// addresses.
fn converge_listener(ctx: &Context, listener: &Listener) -> Result<Value, String> {
    let s = &ctx.roles;
    if !access::valid_hostname(&listener.hostname) {
        return Err("params.listener.hostname is not a host name".into());
    }
    if !listener.address.is_private() {
        return Err("params.listener.address must be a private IPv4 address".into());
    }
    let bridge = access::bridge_gateway(s)?;
    let mut binds = vec![listener.address];
    binds.extend(bridge.filter(|b| *b != listener.address));
    let applied = crate::caddy::block_on(crate::caddy::node(s).set_listener(Some(
        crate::caddy::Listener {
            hostname: listener.hostname.clone(),
            binds: binds.clone(),
            port: access::INSTANCE_REVERB_PORT,
            upstream: s.websocket_port,
        },
    )))??;
    Ok(json!({
        "hostname": listener.hostname, "port": access::INSTANCE_REVERB_PORT,
        "addresses": binds.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "bridge_address": bridge.map(|b| b.to_string()),
        "changed": applied != crate::caddy::Applied::Unchanged,
    }))
}

pub fn listener(ctx: &Context, params: &Value) -> Result<Value, String> {
    let listener: Listener = serde_json::from_value(params["listener"].clone())
        .map_err(|err| format!("params.listener: {err}"))?;
    let _lock = super::role::lock(&ctx.roles)?;
    let result = converge_listener(ctx, &listener)?;
    ctx.websocket_enabled.send_if_modified(|enabled| {
        let changed = !*enabled;
        *enabled = true;
        changed
    });
    Ok(json!({"listener": result}))
}
