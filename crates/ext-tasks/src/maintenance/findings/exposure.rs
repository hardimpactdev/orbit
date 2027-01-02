//! Whether the public reaches an affected component that runs in production.
//!
//! Only one thing is ever confirmed: an active public Route ends at a running production Instance whose live release has the component
//! installed. Everything else is unconfirmed with the first thing that is missing. That is no claim that nobody can reach it, and none
//! that the vulnerable code runs.

use orbit_extension::{InstanceReach, PublicRoute};
use orbit_proto::dependencies::Observed;
use serde::Serialize;

use super::place::Component;
use crate::maintenance::dependencies::Standing;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct Exposure {
    status: Status,
    /// What is missing. `None` when it is confirmed.
    reason: Option<Reason>,
    /// The running release that the component was observed in.
    release: Option<String>,
    /// The public Routes that end at the production Instance, also when something else is missing.
    routes: Vec<PublicRoute>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    PublicProduction,
    Unconfirmed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Reason {
    /// Only the lockfiles of a branch name it. They do not prove that it is deployed anywhere.
    LockfileOnly,
    /// It is a package of a node, and nothing proves which Process uses it.
    UnlinkedPackage,
    NotProduction,
    NotRunning,
    /// Nothing proves that the live release is the one that was observed.
    ReleaseUnknown,
    /// Nothing proves any more that the component is affected.
    MatchUnverified,
    NotInstalled,
    /// Its package manager keeps no record of what it installed.
    InstallationUnknown,
    /// A public Route may end there, and is being changed.
    RouteChanging,
    NoPublicRoute,
}

impl Exposure {
    pub(super) fn unconfirmed(reason: Reason) -> Self {
        Self {
            status: Status::Unconfirmed,
            reason: Some(reason),
            release: None,
            routes: Vec::new(),
        }
    }

    /// That of a finding with `components` at an Instance that `reach` tells of.
    pub(super) fn of_instance(
        components: &[Component],
        reach: &InstanceReach,
        observed: Option<&Observed>,
        standing: Standing,
    ) -> Self {
        if !reach.production {
            return Self::unconfirmed(Reason::NotProduction);
        }
        let live = observed.filter(|observed| {
            standing == Standing::Confirmed
                && observed.commit.is_some()
                && observed.commit == reach.live_commit
        });
        let release = live.and_then(|observed| observed.release.clone());
        let proven = || components.iter().filter(|one| !one.unverified);
        let missing = if !reach.running {
            Some(Reason::NotRunning)
        } else if release.is_none() {
            Some(Reason::ReleaseUnknown)
        } else if proven().next().is_none() {
            Some(Reason::MatchUnverified)
        } else if proven().any(|one| one.installed == Some(true)) {
            match (reach.routes.is_empty(), reach.ambiguous) {
                (false, _) => None,
                (true, true) => Some(Reason::RouteChanging),
                (true, false) => Some(Reason::NoPublicRoute),
            }
        } else if proven().any(|one| one.installed.is_none()) {
            Some(Reason::InstallationUnknown)
        } else {
            Some(Reason::NotInstalled)
        };
        Self {
            status: if missing.is_none() {
                Status::PublicProduction
            } else {
                Status::Unconfirmed
            },
            reason: missing,
            release,
            routes: reach.routes.clone(),
        }
    }
}
