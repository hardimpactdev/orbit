use std::net::Ipv4Addr;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    conditional::object,
    invalid,
    ipv4_link::{self, State, VethTarget},
    Failure, System,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    target: VethTarget,
    address: Ipv4Addr,
    state: State,
}

/// The verified IPv4 address state on the admitted endpoint.
#[derive(Debug, Serialize)]
pub struct Ipv4Address {
    state: State,
    address: Ipv4Addr,
}

/// Converges one IPv4 host address on an owned veth in a pinned namespace.
///
/// # Errors
///
/// Invalid input or a changed namespace, endpoint, or address identity. A failed command
/// or a readback that disagrees with the requested state also fails.
pub fn ipv4_address_ensure(system: &impl System, input: &Value) -> Result<Ipv4Address, Failure> {
    let order: Input = object(input)?;
    if !ipv4_link::unicast(order.address) {
        return Err(invalid("IPv4 host address"));
    }

    let network = order.target.open(system)?;
    let address = order.address.to_string();
    let prefix = format!("{address}/32");
    let present = || observe(&order, &order.target.addresses(system, &network)?);
    if present()? != (order.state == State::Present) {
        let mut command = vec!["-4", "address"];
        match order.state {
            State::Present => command.extend([
                "add",
                &prefix,
                "scope",
                "global",
                "noprefixroute",
                "dev",
                &order.target.interface,
            ]),
            State::Absent => command.extend([
                "delete",
                &prefix,
                "scope",
                "global",
                "dev",
                &order.target.interface,
            ]),
        }
        network.write(system, &command)?;
    }

    if present()? != (order.state == State::Present) {
        return Err(ipv4_link::failed());
    }
    network.still(system)?;
    Ok(Ipv4Address {
        state: order.state,
        address: order.address,
    })
}

fn observe(order: &Input, addresses: &[Value]) -> Result<bool, Failure> {
    let matching: Vec<_> = addresses
        .iter()
        .filter(|entry| {
            entry.get("family").and_then(Value::as_str) == Some("inet")
                && entry
                    .get("local")
                    .and_then(Value::as_str)
                    .and_then(|value| value.parse::<Ipv4Addr>().ok())
                    == Some(order.address)
        })
        .collect();
    match matching.as_slice() {
        [] => Ok(false),
        [entry]
            if entry.get("prefixlen").and_then(Value::as_u64) == Some(32)
                && entry.get("scope").and_then(Value::as_str) == Some("global")
                && entry.get("label").and_then(Value::as_str) == Some(&order.target.interface)
                && entry.get("noprefixroute").and_then(Value::as_bool) == Some(true)
                && entry.get("valid_life_time").and_then(Value::as_u64)
                    == Some(u64::from(u32::MAX))
                && entry.get("preferred_life_time").and_then(Value::as_u64)
                    == Some(u64::from(u32::MAX))
                && entry.get("peer").is_none()
                && entry.get("broadcast").is_none() =>
        {
            Ok(true)
        }
        _ => Err(Failure::new(
            "ipv4.address_conflict",
            "IPv4 address already belongs to a different configuration",
        )),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn address_cleanup_matches_only_the_owned_host_address() {
        let order: Input = object(&json!({
            "target": {
                "interface":"vp0", "ifindex":11,
                "namespace":{"path":"/run/probes/slot/pin", "owner":"a".repeat(64), "device":3, "inode":4}
            },
            "address":"169.254.254.2",
            "state":"absent",
        })).expect("typed order");
        assert!(!observe(&order, &[]).expect("already removed"));
        let mut address = json!({
            "family":"inet", "local":"169.254.254.2", "prefixlen":32, "scope":"global", "label":"vp0",
            "noprefixroute":true, "valid_life_time":u32::MAX, "preferred_life_time":u32::MAX,
        });
        assert!(observe(&order, &[address.clone()]).expect("matched address"));
        address["prefixlen"] = json!(24);
        assert_eq!(
            observe(&order, &[address.clone()])
                .expect_err("foreign prefix")
                .code,
            "ipv4.address_conflict"
        );
        address["local"] = json!("169.254.254.3");
        assert!(!observe(&order, &[address]).expect("unrelated address"));
    }
}
