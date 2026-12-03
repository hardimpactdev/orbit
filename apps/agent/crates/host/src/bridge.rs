use std::net::Ipv4Addr;
use std::num::NonZeroU32;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::{conditional::object, invalid, Failure, System};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    interface: String,
    address: Ipv4Addr,
    ifindex: Option<NonZeroU32>,
}

#[derive(Deserialize)]
struct Link {
    ifname: String,
    ifindex: NonZeroU32,
    linkinfo: Option<LinkInfo>,
    addr_info: Vec<Address>,
}

#[derive(Deserialize)]
struct LinkInfo {
    info_kind: String,
}

#[derive(Deserialize)]
struct Address {
    family: String,
    local: String,
}

/// The qualified identity of one bridge interface.
#[derive(Debug, Serialize)]
pub struct BridgeIdentity {
    interface: String,
    address: Ipv4Addr,
    ifindex: NonZeroU32,
}

/// Reads one named Linux bridge and verifies an exact local IPv4.
///
/// # Errors
///
/// Invalid input, a failed read, or a link that does not match the requested identity.
pub fn bridge_link_read(
    system: &impl System,
    input: &serde_json::Value,
) -> Result<BridgeIdentity, Failure> {
    let Input {
        interface,
        address,
        ifindex,
    } = object(input)?;
    if interface.len() > 15
        || !interface
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        || !interface
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
        || address.is_unspecified()
        || address.is_multicast()
        || address.is_broadcast()
    {
        return Err(invalid("bridge interface or address"));
    }

    let unreadable = || Failure::new("bridge.link_read_failed", "cannot read bridge identity");
    let output = system
        .run_clean(
            Duration::from_secs(3),
            &[
                "/usr/sbin/ip",
                "-json",
                "-details",
                "-4",
                "address",
                "show",
                "dev",
                &interface,
            ]
            .map(str::to_owned),
        )
        .map_err(|_| unreadable())?;
    let links: Vec<Link> = serde_json::from_str(&output).map_err(|_| unreadable())?;
    let [link] = links.as_slice() else {
        return Err(unreadable());
    };
    if link.ifname != interface
        || !link
            .linkinfo
            .as_ref()
            .is_some_and(|info| info.info_kind == "bridge")
        || ifindex.is_some_and(|expected| expected != link.ifindex)
        || !link
            .addr_info
            .iter()
            .any(|entry| entry.family == "inet" && entry.local.parse::<Ipv4Addr>() == Ok(address))
    {
        return Err(Failure::new(
            "bridge.link_mismatch",
            "bridge identity differs from the requested identity",
        ));
    }

    Ok(BridgeIdentity {
        interface,
        address,
        ifindex: link.ifindex,
    })
}
