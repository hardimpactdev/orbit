//! A nested-fleet Project's setting, shared by the Gateway (which stores and validates it) and the agent (which makes,
//! converges and checks its Instances from it).
//!
//! A nested-fleet Instance runs its own Incus with an inner Orbit fleet: an inner Gateway guest and the app nodes it
//! manages (Orbit's own `gateway`, `app-dev` and `app-prod`). Each Instance keeps that fleet on its own custom volume
//! `inner-<id>`, mounted at [`MOUNT`]. A default's seed is a pair: `seed-<commit>` of the container and of its inner
//! volume, taken only after the fleet runs the Instance's commit ([`NestedFleet`]). A copy starts from both halves.
//!
//! Nested-ness belongs to an Instance, not to its Project: a Project's plain Instances stay plain when the Project gets
//! a fleet, and only copies of a nested default are nested.

use std::net::Ipv4Addr;

use serde::{Deserialize, Serialize};

/// Where an Instance's inner volume is mounted.
pub const MOUNT: &str = "/srv/inner-pool";

/// The Incus device name of an Instance's inner volume.
pub const DEVICE: &str = "inner-pool";

/// The most inner app nodes a Project names.
pub const MAX_NODES: usize = 15;

/// The members a request may name.
pub const MEMBERS: [&str; 6] = ["api", "hub", "nodes", "inner_size", "memory", "swap"];

/// The inner Hub's guest when the Project names none.
pub const DEFAULT_HUB: &str = "gateway";
/// An inner volume's size when the Project names none (where the pool needs one: ZFS).
pub const DEFAULT_INNER_SIZE: &str = "30GiB";
/// A nested Instance's memory and swap limits when the Project names none.
pub const DEFAULT_MEMORY: &str = "12GiB";
pub const DEFAULT_SWAP: &str = "12GiB";

/// The ID map size of a nested Instance: room for the inner Incus to give its guests their own maps.
pub const IDMAP_SIZE: &str = "2000000";

/// The fleet phase's bounded steps, in seconds; the agent gives each step at most its own and the phase at most
/// [`PHASE_SECONDS`], and the Gateway waits for a nested order [`ORDER_EXTRA_SECONDS`] longer than for a plain one.
pub mod budget {
    /// The commit's locked release build of the Gateway and the agent.
    pub const BUILD: u64 = 2700;
    /// Publishing the build (`orbit-runtime-refresh`) and the inner Gateway answering again.
    pub const REFRESH: u64 = 600;
    /// The inner nodes joined (`fanout-fleet join`).
    pub const JOIN: u64 = 600;
    /// The Gateway's agent on every node (`fanout-fleet agents`).
    pub const AGENTS: u64 = 600;
    /// One full converge of every node (`fanout-fleet converge`).
    pub const CONVERGE: u64 = 1800;
    /// Starting guests, reads and the proof of every node.
    pub const PROOF: u64 = 600;
}

/// The whole fleet phase: the sum of its steps.
pub const PHASE_SECONDS: u64 = budget::BUILD
    + budget::REFRESH
    + budget::JOIN
    + budget::AGENTS
    + budget::CONVERGE
    + budget::PROOF;

/// What a nested `instance.create` or `instance.deploy` order adds to the Gateway's wait: the fleet phase, the inner
/// guests' stop and start around the paired seed, and a margin, so the Gateway never gives up (and frees the default's
/// seed for a deploy) while the agent is still inside its bounds.
pub const ORDER_EXTRA_SECONDS: u64 = PHASE_SECONDS + 900;

/// The inner volume of Instance `id`.
#[must_use]
pub fn volume(id: u64) -> String {
    format!("inner-{id}")
}

fn default_hub() -> String {
    DEFAULT_HUB.to_owned()
}

/// A Project's inner Orbit fleet: where its Gateway answers, which guest runs it, the app nodes it manages, and how
/// the Instance is sized. The agent's `fleet` phase brings that fleet onto the Instance's commit and proves it before
/// any seed: the Gateway runtime built from the commit, every node on the Gateway's agent, one full converge after any
/// change, and every node online, its roles active and its health `healthy` (its reported runtimes match).
///
/// Unknown members are ignored when an order carries it, as every additive order field is; the Gateway refuses them in
/// a request ([`MEMBERS`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NestedFleet {
    /// The inner Gateway's base URL, `http://<private IPv4>:<port>`, as its own guest reaches it.
    pub api: String,
    /// The inner Hub's guest, which also runs the API requests. Written as `hub` only; stored fleets and an earlier Hub's
    /// orders have it as `gateway`.
    #[serde(default = "default_hub", alias = "gateway")]
    pub hub: String,
    /// The inner app nodes, each a guest of that name the inner Gateway manages as a node of that name.
    pub nodes: Vec<String>,
    /// The inner volume's size; [`DEFAULT_INNER_SIZE`] when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inner_size: Option<String>,
    /// The Instance's memory limit; [`DEFAULT_MEMORY`] when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<String>,
    /// The Instance's swap limit; [`DEFAULT_SWAP`] when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swap: Option<String>,
}

/// Why a [`NestedFleet`] was refused: the member and the reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NestedFleetError {
    pub field: &'static str,
    pub message: &'static str,
}

impl std::fmt::Display for NestedFleetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "nested_fleet.{}: {}", self.field, self.message)
    }
}

impl std::error::Error for NestedFleetError {}

impl NestedFleet {
    /// Checks every member.
    ///
    /// # Errors
    ///
    /// [`NestedFleetError`] for the first member outside its grammar.
    pub fn validate(&self) -> Result<(), NestedFleetError> {
        let err = |field, message| Err(NestedFleetError { field, message });
        if !api_url(&self.api) {
            return err("api", "must be http://<private IPv4>:<port> with no path");
        }
        if !guest_name(&self.hub) {
            return err("hub", "must be an Incus container name");
        }
        if self.nodes.is_empty() || self.nodes.len() > MAX_NODES {
            return err("nodes", "must name 1 to 15 inner nodes");
        }
        for (i, node) in self.nodes.iter().enumerate() {
            if !guest_name(node) {
                return err("nodes", "each must be an Incus container name");
            }
            if self.nodes[..i].contains(node) || *node == self.hub {
                return err("nodes", "must not repeat a name or name the hub");
            }
        }
        for (field, value) in [
            ("inner_size", &self.inner_size),
            ("memory", &self.memory),
            ("swap", &self.swap),
        ] {
            if value.as_deref().is_some_and(|v| !size(v)) {
                return err(field, "must be a whole number of MiB, GiB or TiB");
            }
        }
        Ok(())
    }

    /// Every inner guest, the Gateway's first.
    pub fn guests(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.hub.as_str()).chain(self.nodes.iter().map(String::as_str))
    }

    #[must_use]
    pub fn inner_size(&self) -> &str {
        self.inner_size.as_deref().unwrap_or(DEFAULT_INNER_SIZE)
    }

    #[must_use]
    pub fn memory(&self) -> &str {
        self.memory.as_deref().unwrap_or(DEFAULT_MEMORY)
    }

    #[must_use]
    pub fn swap(&self) -> &str {
        self.swap.as_deref().unwrap_or(DEFAULT_SWAP)
    }
}

/// Where a node stages a nested default from: a matched pair the fan-out tooling keeps (a container whose `base-*`
/// snapshots each have a twin of the same name on the volume its `inner-pool` device attaches), as `<project>/<instance>`
/// in the node's own Incus. A node setting, so only an operator names it.
#[must_use]
pub fn valid_source(source: &str) -> bool {
    source.split_once('/').is_some_and(|(project, instance)| {
        crate::role_settings::is_incus_name(project) && project != "default" && guest_name(instance)
    })
}

/// An Incus container name: a host name label.
fn guest_name(name: &str) -> bool {
    (1..=63).contains(&name.len())
        && name.as_bytes()[0].is_ascii_alphabetic()
        && !name.ends_with('-')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// `http://<private IPv4>:<port>` with nothing after it. The agent runs `curl` on it inside the inner Gateway guest.
fn api_url(url: &str) -> bool {
    let Some((host, port)) = url
        .strip_prefix("http://")
        .and_then(|rest| rest.split_once(':'))
    else {
        return false;
    };
    host.parse::<Ipv4Addr>()
        .is_ok_and(|ip| ip.is_private() || ip.is_loopback())
        && !port.starts_with('0')
        && port.parse::<u16>().is_ok_and(|p| p > 0)
}

/// A positive whole number of MiB, GiB or TiB, as Incus takes a size.
fn size(value: &str) -> bool {
    ["MiB", "GiB", "TiB"].iter().any(|unit| {
        value.strip_suffix(unit).is_some_and(|n| {
            (1..=6).contains(&n.len())
                && !n.starts_with('0')
                && n.bytes().all(|b| b.is_ascii_digit())
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fleet() -> NestedFleet {
        NestedFleet {
            api: "http://10.232.2.11:8080".into(),
            hub: DEFAULT_HUB.into(),
            nodes: vec!["app-dev".into(), "app-prod".into()],
            inner_size: Some("64GiB".into()),
            memory: Some("32GiB".into()),
            swap: None,
        }
    }

    #[test]
    fn orbits_own_fleet_is_valid_and_defaults_fill_the_rest() {
        let f = fleet();
        f.validate().unwrap();
        assert_eq!(f.swap(), DEFAULT_SWAP);
        assert_eq!(
            f.guests().collect::<Vec<_>>(),
            ["gateway", "app-dev", "app-prod"]
        );
        assert_eq!(volume(42), "inner-42");
        let parsed: NestedFleet =
            serde_json::from_value(serde_json::json!({"api": f.api, "nodes": ["app-dev"]}))
                .unwrap();
        assert_eq!(parsed.hub, "gateway");
        // A stored fleet, or an earlier Hub's order.
        let stored: NestedFleet = serde_json::from_value(
            serde_json::json!({"api": f.api, "gateway": "inner", "nodes": ["app-dev"]}),
        )
        .unwrap();
        assert_eq!(serde_json::to_value(&stored).unwrap()["hub"], "inner");
    }

    #[test]
    fn refuses_each_member_outside_its_grammar() {
        type Change = fn(&mut NestedFleet);
        let cases: [(&str, Change); 9] = [
            ("api", |f| f.api = "https://10.0.0.1:8080".into()),
            ("api", |f| f.api = "http://10.0.0.1:8080/api".into()),
            ("api", |f| f.api = "http://8.8.8.8:8080".into()),
            ("api", |f| f.api = "http://10.0.0.1".into()),
            ("hub", |f| f.hub = "-g".into()),
            ("nodes", |f| f.nodes.clear()),
            ("nodes", |f| f.nodes.push("app-dev".into())),
            ("nodes", |f| f.nodes.push("gateway".into())),
            ("memory", |f| f.memory = Some("12G".into())),
        ];
        for (field, change) in cases {
            let mut f = fleet();
            change(&mut f);
            assert_eq!(f.validate().unwrap_err().field, field, "{f:?}");
        }
    }

    #[test]
    fn a_source_names_a_project_and_a_container() {
        assert!(valid_source("orbit-instances-nested/orbit-base"));
        for bad in ["orbit-base", "default/orbit-base", "a/b/c", "p/-x", "/x"] {
            assert!(!valid_source(bad), "{bad}");
        }
    }

    #[test]
    fn an_order_ignores_additive_members() {
        let raw = serde_json::json!({"api": "http://10.0.0.1:8080", "nodes": ["n"], "later": "x"});
        let f: NestedFleet = serde_json::from_value(raw).unwrap();
        assert_eq!(f.nodes, ["n"]);
    }
}
