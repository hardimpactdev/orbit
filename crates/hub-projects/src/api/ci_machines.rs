//! Which machine a self-hosted runner is on (`ci:inventory`). GitHub does not say it, so it is told only when it is certain.

use std::collections::{BTreeSet, HashMap};

/// A runner that Orbit registered itself, and the machine it did that for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Registration {
    pub runner: String,
    /// `owner/name`.
    pub repository: String,
    /// The organization, when the runner is one of its Scale Set and so can be in its own listing.
    pub organization: Option<String>,
    pub node: String,
}

/// Where a runner is listed.
#[derive(Debug, Clone, Copy)]
pub(super) enum Place<'a> {
    Organization(&'a str),
    Repository(&'a str),
}

impl Registration {
    fn is_of(&self, name: &str, place: Place<'_>) -> bool {
        self.runner == name
            && match place {
                Place::Organization(account) => self
                    .organization
                    .as_deref()
                    .is_some_and(|own| own.eq_ignore_ascii_case(account)),
                Place::Repository(repository) => self.repository.eq_ignore_ascii_case(repository),
            }
    }
}

/// The node that the runner `name` is on: the one it was registered for, or else the one whose name it has. `None` unless
/// exactly one fits.
pub(super) fn node_of(
    name: &str,
    labels: &[String],
    os: &str,
    place: Place<'_>,
    registrations: &[Registration],
    machines: &HashMap<String, String>,
) -> Option<String> {
    let registered: BTreeSet<&str> = registrations
        .iter()
        .filter(|one| one.is_of(name, place))
        .map(|one| &*one.node)
        .collect();
    if !registered.is_empty() {
        return only(registered);
    }
    let name = name.to_ascii_lowercase();
    let mut rests = vec![&*name];
    let labels: Vec<String> = labels.iter().map(|one| one.to_ascii_lowercase()).collect();
    for label in &labels {
        let rest = name.strip_prefix(&**label);
        rests.extend(rest.and_then(|rest| rest.strip_prefix('-')));
    }
    let named = machines
        .keys()
        .filter(|machine| rests.iter().any(|rest| names(rest, machine)));
    let node = only(named.map(|machine| &**machine).collect())?;
    fits(os, &machines[&node]).then_some(node)
}

fn only(nodes: BTreeSet<&str>) -> Option<String> {
    match nodes.len() {
        1 => nodes.first().map(|node| (*node).to_owned()),
        _ => None,
    }
}

/// Whether `rest` is `machine`, or `machine` with a number.
fn names(rest: &str, machine: &str) -> bool {
    let Some(tail) = rest.strip_prefix(&*machine.to_ascii_lowercase()) else {
        return false;
    };
    tail.is_empty()
        || tail.strip_prefix('-').is_some_and(|number| {
            !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
        })
}

/// Whether a runner that reports `os` can be on a machine of `platform`. GitHub reports `unknown` for one that never ran.
fn fits(os: &str, platform: &str) -> bool {
    match &*os.to_ascii_lowercase() {
        "linux" => platform == "linux",
        "macos" | "osx" | "darwin" => platform == "macos",
        "windows" | "win" => false,
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(name: &str, labels: &[&str], os: &str, machines: &[(&str, &str)]) -> Option<String> {
        let labels: Vec<String> = labels.iter().map(|one| (*one).to_owned()).collect();
        let machines = machines
            .iter()
            .map(|(name, platform)| ((*name).to_owned(), (*platform).to_owned()))
            .collect();
        let registrations = [
            registration("ci-one", "acme/shop", None, "shark"),
            registration("ci-two", "acme/shop", Some("acme"), "shark"),
            registration("ci-two", "acme/blog", Some("acme"), "sabre"),
        ];
        let place = Place::Repository("acme/shop");
        node_of(name, &labels, os, place, &registrations, &machines)
    }

    fn registration(
        runner: &str,
        repository: &str,
        organization: Option<&str>,
        node: &str,
    ) -> Registration {
        Registration {
            runner: runner.into(),
            repository: repository.into(),
            organization: organization.map(Into::into),
            node: node.into(),
        }
    }

    const FLEET: &[(&str, &str)] = &[("beast", "linux"), ("sabre", "linux"), ("nick", "macos")];

    #[test]
    fn a_runner_named_as_one_machine_is_on_it() {
        for (name, labels, os, expected) in [
            ("sabre", &["orbit-linux"][..], "Linux", Some("sabre")),
            ("Sabre", &[], "linux", Some("sabre")),
            ("sabre-2", &[], "linux", Some("sabre")),
            (
                "orbit-linux-beast-1",
                &["self-hosted", "orbit-linux"],
                "Linux",
                Some("beast"),
            ),
            ("orbit-mac-nick", &["orbit-mac"], "macOS", Some("nick")),
            ("sabre", &[], "unknown", Some("sabre")),
            // The start of the name is no label of the runner, so what it means is not known.
            ("orbit-linux-beast-1", &["self-hosted"], "Linux", None),
            ("beast-old", &[], "linux", None),
            ("beastie", &[], "linux", None),
            ("build", &[], "linux", None),
            // A Linux runner is not on a Mac that is called the same.
            ("nick", &[], "Linux", None),
            ("sabre", &[], "Windows", None),
        ] {
            assert_eq!(
                node(name, labels, os, FLEET).as_deref(),
                expected,
                "{name} {os}"
            );
        }
    }

    #[test]
    fn two_machines_with_like_names_give_no_node() {
        let like = &[
            ("beast", "linux"),
            ("beast-1", "linux"),
            ("linux-beast", "linux"),
        ];
        assert_eq!(node("beast-1", &[], "linux", like), None);
        assert_eq!(node("orbit-beast-1", &["orbit"], "linux", like), None);
        assert_eq!(
            node(
                "orbit-linux-beast",
                &["orbit", "orbit-linux"],
                "linux",
                like
            ),
            None
        );
        assert_eq!(
            node("beast-2", &[], "linux", like).as_deref(),
            Some("beast")
        );
    }

    #[test]
    fn a_registration_goes_before_the_name_and_counts_where_it_was_made() {
        let fleet = &[("shark", "linux"), ("ci-one", "linux")];
        assert_eq!(
            node("ci-one", &[], "linux", fleet).as_deref(),
            Some("shark")
        );
        assert_eq!(
            node("ci-two", &[], "linux", fleet).as_deref(),
            Some("shark")
        );
        // The organization has two of that name, on two machines.
        let registrations = [
            registration("ci-two", "acme/shop", Some("acme"), "shark"),
            registration("ci-two", "acme/blog", Some("acme"), "sabre"),
        ];
        let machines = HashMap::new();
        let place = Place::Organization("acme");
        assert_eq!(
            node_of("ci-two", &[], "linux", place, &registrations, &machines),
            None
        );
        assert_eq!(
            node_of(
                "ci-two",
                &[],
                "linux",
                place,
                &registrations[..1],
                &machines
            )
            .as_deref(),
            Some("shark")
        );
        let place = Place::Organization("other");
        assert_eq!(
            node_of("ci-two", &[], "linux", place, &registrations, &machines),
            None
        );
    }
}
