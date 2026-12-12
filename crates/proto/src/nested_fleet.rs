//! A nested-fleet Project's setting, shared by the Gateway (which stores and validates it) and the agent (which makes its
//! Instances from it).
//!
//! A nested-fleet Project's development Instances run their own Incus with an inner fleet of containers (such as
//! Orbit's own `gateway`, `app-dev` and `app-prod`). Each Instance keeps that fleet on its own custom volume
//! `inner-<id>`, mounted at [`MOUNT`]. A default's seed is a pair: `seed-<commit>` of the container and of its inner
//! volume, taken after the inner fleet answers its checks. A copy starts from both halves.

use std::net::Ipv4Addr;

use serde::{Deserialize, Serialize};

/// Where an Instance's inner volume is mounted.
pub const MOUNT: &str = "/srv/inner-pool";

/// The Incus device name of an Instance's inner volume.
pub const DEVICE: &str = "inner-pool";

/// The most inner guests a Project names.
pub const MAX_GUESTS: usize = 16;

/// The members a request may name.
pub const MEMBERS: [&str; 6] = [
    "guests",
    "health_url",
    "checks",
    "inner_size",
    "memory",
    "swap",
];

/// The most fleet checks a Project names.
pub const MAX_CHECKS: usize = 8;

/// One command of the fleet check, run as root in the Instance's workspace after the guests run and the health URL
/// answers, before any seed is taken. It must exit 0. A Project uses it to converge its inner nodes onto the runtime its
/// steps built and to prove they run it, which neither a healthy Gateway nor a new agent binary shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetCheck {
    /// A token naming the check in its failure: lowercase letters, digits and `-`.
    pub name: String,
    /// The `sh -c` command.
    pub command: String,
    /// Its bound, 1 to 900 seconds.
    pub timeout_seconds: u64,
}

/// An inner volume's size when the Project names none (where the pool needs one: ZFS).
pub const DEFAULT_INNER_SIZE: &str = "30GiB";
/// A nested Instance's memory and swap limits when the Project names none.
pub const DEFAULT_MEMORY: &str = "12GiB";
pub const DEFAULT_SWAP: &str = "12GiB";

/// The ID map size of a nested Instance: room for the inner Incus to give its guests their own maps.
pub const IDMAP_SIZE: &str = "101000000";

/// The inner volume of Instance `id`.
#[must_use]
pub fn volume(id: u64) -> String {
    format!("inner-{id}")
}

/// A Project's nested fleet: the inner guests that must run, and how the Instance is sized.
///
/// Unknown members are ignored when an order carries it, as every additive order field is; the Gateway refuses them in
/// a request ([`MEMBERS`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NestedFleet {
    /// The inner Incus containers the fleet check starts and requires running, in start order.
    pub guests: Vec<String>,
    /// An `http://<private IPv4>[:port]/path` URL the fleet check requires a 2xx answer from, from inside the Instance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_url: Option<String>,
    /// The commands that must pass, in order, after the guests and the health URL ([`FleetCheck`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<FleetCheck>,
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
        if self.guests.is_empty() || self.guests.len() > MAX_GUESTS {
            return err("guests", "must name 1 to 16 inner containers");
        }
        for (i, guest) in self.guests.iter().enumerate() {
            if !guest_name(guest) {
                return err("guests", "each must be an Incus container name");
            }
            if self.guests[..i].contains(guest) {
                return err("guests", "must not repeat a name");
            }
        }
        if self
            .health_url
            .as_deref()
            .is_some_and(|url| !health_url(url))
        {
            return err(
                "health_url",
                "must be an http URL on a private IPv4 address",
            );
        }
        if self.checks.len() > MAX_CHECKS {
            return err("checks", "must name at most 8 checks");
        }
        for (i, check) in self.checks.iter().enumerate() {
            let token = (1..=63).contains(&check.name.len())
                && check
                    .name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
            if !token || self.checks[..i].iter().any(|c| c.name == check.name) {
                return err("checks", "each name must be a distinct lowercase token");
            }
            if check.command.trim().is_empty()
                || check.command.len() > 4096
                || check.command.contains('\0')
            {
                return err("checks", "each command must be 1 to 4096 bytes");
            }
            if !(1..=crate::step_limits::MAX_TIMEOUT_SECONDS).contains(&check.timeout_seconds) {
                return err("checks", "each timeout_seconds must be 1 to 900");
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

/// An Incus container name: a host name label.
fn guest_name(name: &str) -> bool {
    (1..=63).contains(&name.len())
        && name.as_bytes()[0].is_ascii_alphabetic()
        && !name.ends_with('-')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// `http://<private IPv4>[:port][/path]`, the path of plain URL characters. The check runs `curl` on it inside the
/// Instance, with the URL as one argument.
fn health_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let (host, port) = match authority.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    let private = host
        .parse::<Ipv4Addr>()
        .is_ok_and(|ip| ip.is_private() || ip.is_loopback());
    let port_ok = port.is_none_or(|p| p.parse::<u16>().is_ok_and(|p| p > 0));
    let path_ok = url.len() <= 512
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/-._~?=&%".contains(&b));
    private && port_ok && path_ok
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
            guests: vec!["gateway".into(), "app-dev".into(), "app-prod".into()],
            health_url: Some("http://10.232.2.11:8080/health".into()),
            checks: vec![FleetCheck {
                name: "converge".into(),
                command: "python3 dev/fanout/fanout-fleet.py converge".into(),
                timeout_seconds: 900,
            }],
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
        assert_eq!(f.inner_size(), "64GiB");
        assert_eq!(volume(42), "inner-42");
    }

    #[test]
    fn refuses_each_member_outside_its_grammar() {
        type Change = fn(&mut NestedFleet);
        let cases: [(&str, Change); 11] = [
            ("guests", |f| f.guests.clear()),
            ("guests", |f| f.guests.push("gateway".into())),
            ("guests", |f| f.guests[0] = "-x".into()),
            ("guests", |f| f.guests[0] = "a b".into()),
            ("health_url", |f| {
                f.health_url = Some("https://10.0.0.1/".into())
            }),
            ("health_url", |f| {
                f.health_url = Some("http://example.com/".into())
            }),
            ("health_url", |f| {
                f.health_url = Some("http://8.8.8.8/".into())
            }),
            ("memory", |f| f.memory = Some("12G".into())),
            ("checks", |f| f.checks[0].name = "Converge".into()),
            ("checks", |f| f.checks[0].timeout_seconds = 901),
            ("checks", |f| f.checks.push(f.checks[0].clone())),
        ];
        for (field, change) in cases {
            let mut f = fleet();
            change(&mut f);
            assert_eq!(f.validate().unwrap_err().field, field, "{f:?}");
        }
        let mut f = fleet();
        f.health_url = Some("http://10.0.0.1/a b".into());
        assert!(f.validate().is_err());
    }

    #[test]
    fn an_order_ignores_additive_members() {
        let raw = serde_json::json!({"guests": ["gateway"], "later": "x"});
        let f: NestedFleet = serde_json::from_value(raw).unwrap();
        assert_eq!(f.guests, ["gateway"]);
    }
}
