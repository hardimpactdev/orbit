//! `orbit-agent wireguard-up` and `wireguard-down`, which the `orbit-vpn@<interface>` unit runs at boot and shutdown.
//! Up applies the stored file, the key file and the DNS marker to the kernel in place; down reverts the link's DNS and
//! deletes the link.

use std::fs;

use serde_json::{Value, json};

use super::config;
use super::host::{self, Host};
use super::live::{self, Desired};
use super::peer_dns;

/// Applies the stored interface and its split DNS.
pub fn up(host: &Host) -> Result<Value, String> {
    let text = fs::read_to_string(host.config()).map_err(|error| {
        format!(
            "wireguard.config_missing: {}: {error}",
            host.config().display()
        )
    })?;
    let stored = config::parse(&text).map_err(|error| {
        format!(
            "wireguard.config_invalid: {}: {error}",
            host.config().display()
        )
    })?;
    if stored.listen_port.is_some() && host.fence().exists() {
        return Err(super::hub::FENCED.into());
    }
    let private_key = host::private_key(host).map_err(String::from)?;
    let desired = Desired::from_stored(host, &stored, host.resolve_attempts)
        .map_err(|error| format!("wireguard.peer_endpoint_unresolved: {error}"))?;
    let applied = live::apply(
        host.kernel.as_ref(),
        &host.interface,
        &private_key,
        &desired,
    )
    .map_err(|error| format!("wireguard.up_failed: {error}"))?;
    let dns = match fs::read_to_string(host.dns_link()) {
        Ok(marker) => {
            let policy = peer_dns::parse_marker(&host.interface, &marker)
                .ok_or("wireguard.peer_dns_marker_invalid")?;
            let changed = !peer_dns::live_matches(host, &policy);
            if changed && !peer_dns::apply(host, &policy) {
                return Err("wireguard.peer_dns_apply_failed".into());
            }
            json!({"server": policy.server, "domains": policy.sorted_domains(), "changed": changed})
        }
        Err(_) => json!(null),
    };
    Ok(json!({
        "interface": host.interface,
        "created": applied.created,
        "key_changed": applied.key_changed,
        "address_changed": applied.addresses_changed(),
        "peers": {
            "added": applied.added.len(),
            "changed": applied.changed.len(),
            "removed": applied.removed.len(),
            "unchanged": applied.unchanged,
        },
        "dns": dns,
    }))
}

/// Reverts the link's DNS and deletes the link.
pub fn down(host: &Host) -> Result<Value, String> {
    let dns_reverted = host.dns_link().exists() && peer_dns::revert(host);
    let deleted = live::delete(host.kernel.as_ref(), &host.interface)
        .map_err(|error| format!("wireguard.down_failed: {error}"))?;
    Ok(json!({"interface": host.interface, "deleted": deleted, "dns_reverted": dns_reverted}))
}
