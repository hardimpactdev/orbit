use std::net::Ipv4Addr;
use std::num::NonZeroU32;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};

use crate::{
    bridge_link_read,
    conditional::object,
    invalid,
    ipv4_link::{self, Network, State, VethTarget},
    Failure, System,
};

const PROTOCOL: &str = "242";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    target: Target,
    owner: String,
    destination: Option<Ipv4Addr>,
    gateway: Option<Ipv4Addr>,
    state: State,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Target {
    Bridge {
        interface: String,
        address: Ipv4Addr,
        ifindex: NonZeroU32,
    },
    NamespaceVeth(VethTarget),
}

impl Target {
    fn interface(&self) -> &str {
        match self {
            Self::Bridge { interface, .. } => interface,
            Self::NamespaceVeth(target) => &target.interface,
        }
    }

    fn verify(&self, system: &impl System, network: &Network<'_>) -> Result<(), Failure> {
        match self {
            Self::Bridge {
                interface,
                address,
                ifindex,
            } => {
                bridge_link_read(
                    system,
                    &json!({"interface":interface,"address":address,"ifindex":ifindex}),
                )?;
            }
            Self::NamespaceVeth(target) => {
                target.addresses(system, network)?;
            }
        }
        Ok(())
    }
}

/// The verified IPv4 route state in the main routing table.
#[derive(Debug, Serialize)]
pub struct Ipv4Route {
    state: State,
    destination: String,
    metric: u32,
}

/// Converges one owned IPv4 main-table route on a qualified bridge or pinned namespace veth.
///
/// # Errors
///
/// Invalid input or a changed namespace, link, or route identity. Command failure and unequal
/// post-write observation also fail.
pub fn ipv4_route_ensure(system: &impl System, input: &Value) -> Result<Ipv4Route, Failure> {
    let order: Input = object(input)?;
    order.validate()?;
    let network = match &order.target {
        Target::Bridge { .. } => Network::Host,
        Target::NamespaceVeth(target) => target.open(system)?,
    };
    let destination = order
        .destination
        .map_or_else(|| "0.0.0.0/0".to_owned(), |address| format!("{address}/32"));
    let metric = route_metric(&order.owner);
    let present = || {
        let routes = network.json(
            system,
            &[
                "-N",
                "-json",
                "-details",
                "-4",
                "route",
                "show",
                "table",
                "main",
                "exact",
                &destination,
            ],
        )?;
        observe(&order, &routes, metric)
    };

    let current = present()?;
    let desired = order.state == State::Present;
    if current || desired {
        order.target.verify(system, &network)?;
    }
    if current != desired {
        let verb = if desired { "add" } else { "delete" };
        let metric = metric.to_string();
        let mut command = vec![
            "-4",
            "route",
            verb,
            "unicast",
            &destination,
            "table",
            "main",
            "proto",
            PROTOCOL,
            "metric",
            &metric,
        ];
        let gateway;
        if let Some(address) = order.gateway {
            gateway = address.to_string();
            command.extend(["via", &gateway]);
        }
        command.extend(["dev", order.target.interface()]);
        if order.gateway.is_some() {
            command.extend(["scope", "global", "onlink"]);
        } else {
            command.extend(["scope", "link"]);
        }
        network.write(system, &command)?;
    }

    if present()? != desired {
        return Err(ipv4_link::failed());
    }
    if desired {
        order.target.verify(system, &network)?;
    }
    network.still(system)?;
    Ok(Ipv4Route {
        state: order.state,
        destination,
        metric,
    })
}

impl Input {
    fn validate(&self) -> Result<(), Failure> {
        if self.owner.len() != 64
            || !self
                .owner
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            || self.destination.is_some() == self.gateway.is_some()
            || self
                .destination
                .or(self.gateway)
                .is_none_or(|address| !ipv4_link::unicast(address))
        {
            return Err(invalid("IPv4 route binding"));
        }
        match &self.target {
            Target::Bridge { .. } if self.gateway.is_some() => {
                Err(invalid("default route on a host bridge"))
            }
            Target::NamespaceVeth(target) if target.namespace.owner() != self.owner => {
                Err(invalid("IPv4 route namespace owner"))
            }
            _ => Ok(()),
        }
    }
}

fn route_metric(owner: &str) -> u32 {
    let digest = Sha256::digest(owner.as_bytes());
    u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]).max(1)
}

fn observe(order: &Input, routes: &[Value], metric: u32) -> Result<bool, Failure> {
    let [route] = routes else {
        return if routes.is_empty() {
            Ok(false)
        } else {
            Err(conflict())
        };
    };
    let destination = route.get("dst").and_then(Value::as_str);
    let expected_destination = match order.destination {
        Some(address) => {
            destination.and_then(|reported| {
                reported
                    .strip_suffix("/32")
                    .unwrap_or(reported)
                    .parse::<Ipv4Addr>()
                    .ok()
            }) == Some(address)
        }
        None => matches!(destination, Some("default" | "0.0.0.0/0")),
    };
    let expected_gateway = match order.gateway {
        Some(address) => {
            route
                .get("gateway")
                .and_then(Value::as_str)
                .and_then(|value| value.parse::<Ipv4Addr>().ok())
                == Some(address)
        }
        None => route.get("gateway").is_none(),
    };
    let scope = if order.gateway.is_some() { "0" } else { "253" };
    let flags = if order.gateway.is_some() {
        json!(["onlink"])
    } else {
        json!([])
    };
    let known_shape = route.as_object().is_some_and(|object| {
        object.keys().all(|key| {
            matches!(
                key.as_str(),
                "type"
                    | "dst"
                    | "gateway"
                    | "dev"
                    | "protocol"
                    | "scope"
                    | "metric"
                    | "flags"
                    | "table"
            )
        })
    });
    if !known_shape
        || !expected_destination
        || !expected_gateway
        || route.get("type").and_then(Value::as_str) != Some("1")
        || route.get("dev").and_then(Value::as_str) != Some(order.target.interface())
        || route.get("protocol").and_then(Value::as_str) != Some(PROTOCOL)
        || route.get("scope").and_then(Value::as_str) != Some(scope)
        || route.get("metric").and_then(Value::as_u64) != Some(u64::from(metric))
        || route.get("flags") != Some(&flags)
        || route
            .get("table")
            .is_some_and(|table| !matches!(table.as_str(), Some("main" | "254")))
    {
        return Err(conflict());
    }
    Ok(true)
}

fn conflict() -> Failure {
    Failure::new(
        "ipv4.route_conflict",
        "main-table route does not match the admitted resource",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_cleanup_refuses_foreign_host_route_even_with_matching_destination_and_bridge() {
        let order: Input = object(&json!({
            "target":{"kind":"bridge","interface":"br0","address":"10.0.0.3","ifindex":42},
            "owner":"a".repeat(64), "destination":"169.254.254.2", "state":"absent",
        }))
        .expect("typed route");
        order.validate().expect("direct return route");
        let metric = route_metric(&order.owner);
        let mut route = json!({
            "type":"1", "dst":"169.254.254.2", "dev":"br0", "protocol":"242", "scope":"253",
            "metric":metric, "flags":[],
        });
        assert!(!observe(&order, &[], metric).expect("already removed"));
        assert!(observe(&order, &[route.clone()], metric).expect("owned route"));
        assert!(observe(&order, &[route.clone(), route.clone()], metric).is_err());
        assert!(observe(&order, &[route.clone()], route_metric(&"b".repeat(64))).is_err());
        route["protocol"] = json!("4");
        assert_eq!(
            observe(&order, &[route], metric)
                .expect_err("foreign route")
                .code,
            "ipv4.route_conflict"
        );
    }

    #[test]
    fn route_default_is_onlink_only_in_its_owned_namespace() {
        let mut value = json!({
            "target":{
                "kind":"namespace_veth","interface":"vp0","ifindex":11,
                "namespace":{"path":"/run/probes/slot/pin", "owner":"a".repeat(64), "device":3, "inode":4}
            },
            "owner":"a".repeat(64), "gateway":"10.0.0.3", "state":"present",
        });
        let typed: Input = object(&value).expect("typed default route");
        typed.validate().expect("owned namespace default");
        let metric = route_metric(&typed.owner);
        let mut route = json!({
            "type":"1", "dst":"default", "gateway":"10.0.0.3", "dev":"vp0", "protocol":"242",
            "scope":"0", "metric":metric, "flags":["onlink"],
        });
        assert!(observe(&typed, &[route.clone()], metric).expect("owned onlink route"));
        route["flags"] = json!([]);
        assert!(observe(&typed, &[route], metric).is_err());
        value["target"] =
            json!({"kind":"bridge","interface":"br0","address":"10.0.0.3","ifindex":42});
        assert!(object::<Input>(&value).expect("typed").validate().is_err());
    }
}
