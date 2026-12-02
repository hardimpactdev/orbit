//! Package preparation for the first Router. PHP must qualify the candidate and
//! retain the cluster/publication holds before binding a plan.
use orbit_executor_core::action::Action;
use orbit_nats::machine::Outcome;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::route_engine::{Step, invalid};

use super::matches_step;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Packages {
    source_list: String,
    caddy: Coordinate,
    openssl: Coordinate,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Coordinate {
    version: String,
    held: bool,
}

impl Packages {
    pub(super) fn steps(node: i64, account: &str, release: &str) -> [Step; 5] {
        let step = |name, action, after: &[&str]| {
            Step::host(
                name,
                node,
                action,
                after.iter().map(|name| (*name).into()).collect(),
                180_000,
                10_000,
            )
        };
        [
            step("refresh-apt", Action::AptIndexRefresh, &[account, release]),
            step("ensure-caddy", Action::PackageEnsure, &["refresh-apt"]),
            step("read-caddy", Action::PackageRead, &["ensure-caddy"]),
            step("ensure-openssl", Action::PackageEnsure, &["read-caddy"]),
            step("read-openssl", Action::PackageRead, &["ensure-openssl"]),
        ]
    }

    /// The approved slice requires both exact coordinates to be installed already.
    /// A reported change is outside that slice and prevents subsequent publication.
    pub(super) fn order_input(&self, bound: &[Step; 5], step: &Step) -> laravel::Result<Value> {
        let Some(index) = bound
            .iter()
            .position(|expected| matches_step(step, expected))
        else {
            return Err(invalid("engine.order_invalid"));
        };
        Ok(match index {
            0 => json!({"source_list": self.source_list}),
            1 => json!({"package": "caddy", "state": "present", "version": self.caddy.version}),
            2 => json!({"package": "caddy"}),
            3 => json!({"package": "openssl", "state": "present", "version": self.openssl.version}),
            4 => json!({"package": "openssl"}),
            _ => unreachable!(),
        })
    }

    // Only correlated receipts from the bound worker may enter this projection.
    pub(super) fn accepts(&self, step: &Step, outcome: &Outcome) -> bool {
        let coordinate = match step.name.as_str() {
            "refresh-apt" => return matches!(outcome, Outcome::Applied { .. }),
            "ensure-caddy" | "ensure-openssl" => {
                return matches!(outcome, Outcome::Applied { changes: 0 });
            }
            "read-caddy" => &self.caddy,
            "read-openssl" => &self.openssl,
            _ => return false,
        };
        matches!(outcome, Outcome::Output { stdout }
        if serde_json::from_str::<Value>(stdout).is_ok_and(|value| value == json!({
            "present": true, "coordinate": coordinate.version, "held": coordinate.held,
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_preparation_binds_exact_coordinates_and_verifies_independent_reads() {
        let packages: Packages = serde_json::from_value(json!({
            "source_list": "/etc/apt/sources.list.d/debian.sources",
            "caddy": {"version": "2.10.2", "held": true},
            "openssl": {"version": "3.5.4-1", "held": false},
        }))
        .unwrap();
        let bound = Packages::steps(4, "read-account", "read-release");
        assert_eq!(bound[0].after, ["read-account", "read-release"]);
        assert_eq!(bound[3].after, ["read-caddy"]);
        assert_eq!(
            packages.order_input(&bound, &bound[1]).unwrap(),
            json!({"package":"caddy","state":"present","version":"2.10.2"})
        );
        assert_eq!(
            packages.order_input(&bound, &bound[4]).unwrap(),
            json!({"package":"openssl"})
        );
        let mut wrong = bound[1].clone();
        wrong.target = "5".into();
        assert!(packages.order_input(&bound, &wrong).is_err());
        assert!(!packages.accepts(&bound[1], &Outcome::Applied { changes: 1 }));
        assert!(packages.accepts(&bound[1], &Outcome::Applied { changes: 0 }));
        let output = |held| Outcome::Output {
            stdout: json!({"present":true,"coordinate":"2.10.2","held":held}).to_string(),
        };
        assert!(packages.accepts(&bound[2], &output(true)));
        assert!(!packages.accepts(&bound[2], &output(false)));
        assert!(!packages.accepts(&bound[4], &output(false)));
    }
}
