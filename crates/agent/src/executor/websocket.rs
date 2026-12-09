//! The websocket listener Caddy serves to Instances.

use std::io::{Read as _, Write as _};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hmac::{Hmac, Mac as _};
use orbit_proto::websocket_apps::App;
use sha2::Sha256;

use serde_json::{Value, json};

use super::{Context, roles::access};

/// Reverb's listener for Instances: its host name and the node's private address.
#[derive(Debug, serde::Deserialize)]
struct Listener {
    hostname: String,
    address: Ipv4Addr,
}

/// Serves Reverb's listener for Instances through the node's Caddy ([`orbit_caddy::Listener`]) and answers its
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
    let applied = orbit_caddy::block_on(crate::executor::roles::caddy::node(s).set_listener(
        Some(orbit_caddy::Listener {
            hostname: listener.hostname.clone(),
            binds: binds.clone(),
            port: access::INSTANCE_REVERB_PORT,
            upstream: s.websocket_port,
        }),
    ))??;
    Ok(json!({
        "hostname": listener.hostname, "port": access::INSTANCE_REVERB_PORT,
        "addresses": binds.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "bridge_address": bridge.map(|b| b.to_string()),
        "changed": applied != orbit_caddy::Applied::Unchanged,
    }))
}

pub fn listener(ctx: &Context, params: &Value) -> Result<Value, String> {
    let listener: Listener = serde_json::from_value(params["listener"].clone())
        .map_err(|err| format!("params.listener: {err}"))?;
    let wait_for_registry = match params.get("wait_for_registry") {
        None => false,
        Some(Value::Bool(wait)) => *wait,
        Some(_) => return Err("params.wait_for_registry must be a boolean".into()),
    };
    let _lock = super::role::lock(&ctx.roles)?;
    let result = converge_listener(ctx, &listener)?;
    ctx.websocket_enabled.send_if_modified(|enabled| {
        let changed = !*enabled;
        *enabled = true;
        changed
    });
    if wait_for_registry {
        let runtime = ctx
            .nats
            .as_ref()
            .ok_or("websocket registry requires NATS")?;
        let mut ready = ctx.websocket_ready.clone();
        runtime.runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(60), ready.wait_for(|ready| *ready))
                .await
                .map_err(|_| "websocket registry did not reach Reverb")?
                .map_err(|_| "websocket registry observer stopped")?;
            Ok::<(), &str>(())
        })?;
    }
    Ok(json!({"listener": result}))
}

/// A read-only Pusher request proves the running Reverb has loaded the current app.
pub(super) fn healthy(ctx: &Context, app: &App) -> bool {
    *ctx.websocket_enabled.borrow()
        && signed_status(ctx.roles.websocket_port, app).is_ok_and(|status| status == *b"200")
}

fn signed_status(port: u16, app: &App) -> std::io::Result<[u8; 3]> {
    if ![&app.app_id, &app.key].into_iter().all(|value| {
        !value.is_empty()
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
    }) {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    let path = format!("/apps/{}/channels", app.app_id);
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let query = format!(
        "auth_key={}&auth_timestamp={timestamp}&auth_version=1.0",
        app.key
    );
    let mut mac =
        Hmac::<Sha256>::new_from_slice(app.secret.as_bytes()).expect("HMAC takes any key");
    mac.update(format!("GET\n{path}\n{query}").as_bytes());
    let signature = format!("{:x}", mac.finalize().into_bytes());

    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let bound = Some(Duration::from_secs(2));
    let mut socket = TcpStream::connect_timeout(&address, Duration::from_secs(1))?;
    socket.set_read_timeout(bound)?;
    socket.set_write_timeout(bound)?;
    write!(
        socket,
        "GET {path}?{query}&auth_signature={signature} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
    )?;
    let mut status = [0; 12];
    socket.read_exact(&mut status)?;
    if !status.starts_with(b"HTTP/1.") || status[8] != b' ' {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    Ok([status[9], status[10], status[11]])
}
