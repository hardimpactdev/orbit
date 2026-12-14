//! Keep provider JSON at the HTTP boundary. Server responses may include credentials.
use std::{collections::BTreeSet, net::IpAddr};

use orbit_extension::{HostResult, Refusal, Secret};
use orbit_gateway_core::{db::Node, upcloud_client};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::policy::{Profile, public};

#[derive(Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Policy {
    pub enabled: bool,
    pub incoming: String,
    pub outgoing: String,
    pub rules: Vec<Value>,
}

impl Policy {
    pub(super) fn desired(rules: Vec<Value>) -> Self {
        Self {
            enabled: true,
            incoming: "drop".into(),
            outgoing: "accept".into(),
            rules,
        }
    }

    pub(super) fn needs_adoption(&self) -> bool {
        // An empty disabled server can already have the desired inbound drop.
        self.enabled || !self.rules.is_empty() || self.outgoing != "accept"
    }

    // A provider can omit an explicit final default. Compare both chains
    // under the defaults in force *now*, including during staging.
    pub(super) fn rules_match(&self, desired: &Self) -> bool {
        fn effective<'a>(rules: &'a [Value], defaults: &Policy) -> Vec<&'a Value> {
            let mut seen = BTreeSet::new();
            rules
                .iter()
                .rev()
                .filter(|rule| {
                    let direction = rule["direction"].as_str().unwrap_or_default();
                    let action = if direction == "in" {
                        &defaults.incoming
                    } else {
                        &defaults.outgoing
                    };
                    !seen.insert(direction)
                        || rule["action"] != *action
                        || rule.as_object().is_none_or(|fields| fields.len() != 2)
                })
                .collect()
        }
        effective(&self.rules, self) == effective(&desired.rules, self)
    }

    pub(super) fn matches(&self, desired: &Self) -> bool {
        self.enabled == desired.enabled
            && self.incoming == desired.incoming
            && self.outgoing == desired.outgoing
            && self.rules_match(desired)
    }

    pub(super) fn visible(&self) -> Value {
        let mut policy = json!(self);
        if let Some(rules) = policy["rules"].as_array_mut() {
            for rule in rules {
                if let Some(fields) = rule.as_object_mut() {
                    fields.remove("comment");
                }
            }
        }
        policy
    }
}

#[derive(Serialize, PartialEq, Eq)]
pub(super) struct Inventory {
    pub public: BTreeSet<IpAddr>,
    pub utility: BTreeSet<IpAddr>,
    private: BTreeSet<IpAddr>,
}

fn identity() -> Refusal {
    Refusal::conflict(
        "upcloud.identity",
        "Verify the server UUID, public address and Node network inventory.",
    )
}

pub(super) fn failure() -> Refusal {
    Refusal::new(
        502,
        "upcloud.provider",
        "Check UpCloud availability, token scope and firewall configuration. A write may be pending. Orbit rereads before retrying.",
    )
}

impl Inventory {
    fn read(server: &Value, profile: &Profile, node: &Node) -> HostResult<Self> {
        if server["uuid"] != profile.uuid {
            return Err(identity());
        }
        let mut inventory = Self {
            public: BTreeSet::new(),
            utility: BTreeSet::new(),
            private: BTreeSet::new(),
        };
        let interfaces = server
            .pointer("/networking/interfaces/interface")
            .and_then(Value::as_array)
            .ok_or_else(identity)?;
        for interface in interfaces {
            let addresses = interface
                .pointer("/ip_addresses/ip_address")
                .and_then(Value::as_array)
                .filter(|addresses| !addresses.is_empty())
                .ok_or_else(identity)?;
            for item in addresses {
                let ip: IpAddr = item["address"]
                    .as_str()
                    .and_then(|s| s.parse().ok())
                    .ok_or_else(identity)?;
                if item["family"] != family(ip) {
                    return Err(identity());
                }
                let bucket = match interface["type"].as_str() {
                    Some("public") if public(ip) => &mut inventory.public,
                    Some("utility") if matches!(ip, IpAddr::V4(v) if v.is_private()) => {
                        &mut inventory.utility
                    }
                    Some("private") => &mut inventory.private,
                    _ => return Err(identity()),
                };
                if !bucket.insert(ip) {
                    return Err(identity());
                }
            }
        }
        // A provider name or an operator-supplied address alone cannot identify a Node.
        let host = node.host.parse::<IpAddr>().ok();
        let lan = node
            .lan_ip
            .as_deref()
            .and_then(|ip| ip.parse::<IpAddr>().ok());
        if !inventory.public.contains(&profile.public_ip)
            || host
                .filter(|ip| public(*ip))
                .is_some_and(|ip| !inventory.public.contains(&ip))
            || lan.is_some_and(|ip| !inventory.private.contains(&ip))
            || !(host.is_some_and(|ip| inventory.public.contains(&ip)) || lan.is_some())
        {
            return Err(identity());
        }
        Ok(inventory)
    }
}

pub(super) fn family(ip: IpAddr) -> &'static str {
    if ip.is_ipv4() { "IPv4" } else { "IPv6" }
}

pub(super) async fn read(
    token: &Secret,
    profile: &Profile,
    node: &Node,
) -> HostResult<(Inventory, Policy)> {
    let server = upcloud_client::get_server(token.expose(), &profile.uuid)
        .await
        .map_err(|_| failure())?;
    let inventory = Inventory::read(&server, profile, node)?;
    let enabled = match server["firewall"].as_str() {
        Some("on") => true,
        Some("off") => false,
        _ => return Err(failure()),
    };
    let default = |key: &str| {
        server[key]
            .as_str()
            .filter(|v| matches!(*v, "accept" | "drop"))
            .map(str::to_owned)
            .ok_or_else(failure)
    };
    let incoming = default("firewall_public_default_incoming_action")?;
    let outgoing = default("firewall_public_default_outgoing_action")?;
    let mut rules = upcloud_client::get_rules(token.expose(), &profile.uuid)
        .await
        .map_err(|_| failure())?;
    for rule in &mut rules {
        rule.as_object_mut()
            .ok_or_else(failure)?
            .retain(|key, val| key != "position" && val != "");
        for key in [
            "source_address_start",
            "source_address_end",
            "destination_address_start",
            "destination_address_end",
        ] {
            if let Some(address) = rule.get_mut(key) {
                let ip: IpAddr = address
                    .as_str()
                    .and_then(|s| s.parse().ok())
                    .ok_or_else(failure)?;
                *address = json!(ip);
            }
        }
    }
    Ok((
        inventory,
        Policy {
            enabled,
            incoming,
            outgoing,
            rules,
        },
    ))
}

pub(super) fn changes(before: &Policy, after: &Policy) -> Value {
    let mut keep = vec![];
    let mut replace = vec![];
    let mut remove = vec![];
    let mut add = vec![];
    for index in 0..before.rules.len().max(after.rules.len()) {
        let list = match (before.rules.get(index), after.rules.get(index)) {
            (Some(a), Some(b)) if a == b => &mut keep,
            (Some(_), Some(_)) => &mut replace,
            (Some(_), None) => &mut remove,
            _ => &mut add,
        };
        list.push(index + 1);
    }
    json!({"keep":keep,"replace":replace,"remove":remove,"add":add})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_final_unconditional_match_of_the_actual_default_is_redundant() {
        let exception =
            json!({"direction":"in","action":"accept","family":"IPv4","protocol":"tcp"});
        let drop = json!({"direction":"in","action":"drop"});
        let out = json!({"direction":"out","action":"accept"});
        let desired = Policy::desired(vec![exception.clone(), drop.clone(), out.clone()]);
        let mut current = Policy::desired(vec![exception.clone()]);
        assert!(current.matches(&desired));
        current.incoming = "accept".into();
        assert!(!current.rules_match(&desired));
        current.incoming = "drop".into();
        current.rules = vec![drop, exception.clone(), out];
        assert!(!current.matches(&desired));
        current.rules = vec![
            exception,
            json!({"direction":"in","action":"drop","family":"IPv4"}),
        ];
        assert!(!current.matches(&desired));
    }
}
