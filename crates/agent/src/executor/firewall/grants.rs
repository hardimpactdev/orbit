//! Who may reach one of the node's own addresses and ports for now, and until when.
//!
//! `firewall/grants.json` keeps each tuple of source, destination and port with its owners, since two transfers can need
//! the same one. The kernel holds one element for it ([`orbit_firewall::policy::grants`]), until the end of the owner that
//! needs it longest. It goes early only when the last owner releases it. The interface is the one that holds the
//! destination, looked up each time.
//!
//! An owner that ends by itself stays on record for as long as another one keeps the tuple: it released nothing, so the
//! connection it opened goes on when that other one does.
//!
//! The grants of a split worker release have no end of their own. They are unsettled, and open over restarts too, until
//! the Hub says which release the web node really serves ([`HostFirewall::settle_grants`]).
//!
//! On a shared host there are none: `ufw` decides there.

use std::net::Ipv4Addr;
use std::sync::LazyLock;

use chrono::{DateTime, Utc};
use orbit_firewall::policy::grants::Grant;
use sha2::Digest as _;
use tokio::sync::Notify;

use super::*;
use crate::executor::instance::split;

/// The grants of replica relays, each `replica:<generation>`. A relay's socket ends with the agent.
pub(crate) const REPLICA: &str = "replica:";
/// The grants of offered bulk artifacts, each `bulk:<artifact>` ([`crate::executor::bulk`]).
pub(crate) const BULK: &str = "bulk:";
/// The grants of split worker releases ([`split::grant_owner`]).
pub(crate) const SPLIT: &str = "split-svc:";

/// Wakes who follows what the Hub says about this node: its addresses and ports.
static KEPT: LazyLock<Notify> = LazyLock::new(Notify::new);

/// One peer, and what of this node it may reach.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct Tuple {
    pub source: Ipv4Addr,
    /// One of the node's own addresses.
    pub destination: Ipv4Addr,
    pub port: NonZeroU16,
}

/// When an owner's need ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum End {
    Until(DateTime<Utc>),
    /// The Hub has yet to say whether the release it belongs to serves.
    Unsettled,
    /// It belongs to the release that serves.
    Settled,
}

impl End {
    fn passed(self, now: DateTime<Utc>) -> bool {
        matches!(self, Self::Until(until) if until <= now)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
    #[serde(flatten)]
    tuple: Tuple,
    owners: BTreeMap<String, End>,
}

/// Every grant of the node.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Held {
    grants: Vec<Record>,
    /// The digest of the `lan_peers.json` that was taken over. That file stays for an agent from before grants, which an
    /// update that rolls back brings back. When such an agent changed it, it is taken over again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    converted: Option<String>,
}

impl Held {
    /// Gives `owner` exactly `tuples` until `end`. Answers the tuples that nobody owns any more.
    pub(super) fn hold(&mut self, owner: &str, tuples: &[Tuple], end: End) -> Vec<Tuple> {
        for &tuple in tuples {
            let at = self.grants.iter().position(|held| held.tuple == tuple);
            let at = at.unwrap_or_else(|| {
                self.grants.push(Record {
                    tuple,
                    owners: BTreeMap::new(),
                });
                self.grants.len() - 1
            });
            let owners = &mut self.grants[at].owners;
            // A repeated order says nothing new about the release that serves.
            if !(end == End::Unsettled && owners.get(owner) == Some(&End::Settled)) {
                owners.insert(owner.to_owned(), end);
            }
        }
        self.drop_owners(|name, tuple| name == owner && !tuples.contains(tuple))
    }

    /// Takes the owners that `gone` names off every tuple. Answers the tuples that nobody owns any more.
    pub(super) fn release(&mut self, gone: impl Fn(&str) -> bool) -> Vec<Tuple> {
        self.drop_owners(|owner, _| gone(owner))
    }

    fn drop_owners(&mut self, gone: impl Fn(&str, &Tuple) -> bool) -> Vec<Tuple> {
        let mut left = Vec::new();
        self.grants.retain_mut(|held| {
            let tuple = held.tuple;
            held.owners.retain(|owner, _| !gone(owner, &tuple));
            if held.owners.is_empty() {
                left.push(tuple);
            }
            !held.owners.is_empty()
        });
        left
    }

    /// Forgets the tuples whose every owner ended by itself.
    fn prune(&mut self, now: DateTime<Utc>) {
        self.grants
            .retain(|held| held.owners.values().any(|end| !end.passed(now)));
    }

    /// The tuples that are open at `now`, each with the time left.
    fn open(&self, now: DateTime<Utc>) -> Vec<(Tuple, Option<std::time::Duration>)> {
        let mut out = Vec::new();
        for held in &self.grants {
            let mut last = None;
            let mut stays = false;
            for end in held.owners.values() {
                match end {
                    End::Until(until) => last = last.max(Some(*until)),
                    End::Unsettled | End::Settled => stays = true,
                }
            }
            if stays {
                out.push((held.tuple, None));
            } else if let Some(left) = last.and_then(|until| (until - now).to_std().ok())
                && !left.is_zero()
            {
                out.push((held.tuple, Some(left)));
            }
        }
        out
    }

    fn owners(&self) -> impl Iterator<Item = (&str, End, Tuple)> {
        self.grants.iter().flat_map(|held| {
            let owners = held.owners.iter();
            owners.map(|(owner, end)| (owner.as_str(), *end, held.tuple))
        })
    }

    #[cfg(test)]
    pub(super) fn by_owner(&self) -> BTreeMap<String, Vec<Tuple>> {
        let mut out: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for (owner, _, tuple) in self.owners() {
            out.entry(owner.to_owned()).or_default().push(tuple);
        }
        out
    }

    /// The Instances whose split worker release has an unsettled grant.
    pub(super) fn unsettled(&self) -> BTreeSet<u64> {
        self.owners()
            .filter(|(_, end, _)| *end == End::Unsettled)
            .filter_map(|(owner, ..)| split::grant_instance(owner))
            .collect()
    }
}

/// One entry of the `lan_peers.json` of an agent from before grants.
#[derive(Deserialize)]
struct LanPeer {
    source: Ipv4Addr,
    port: NonZeroU16,
}

impl<N: Copy> HostFirewall<'_, N> {
    pub(super) fn grants_path(&self) -> PathBuf {
        Path::new(&self.roles.state).join("firewall/grants.json")
    }

    pub(super) fn held_grants(&self) -> Result<Held, String> {
        read_json(&self.grants_path()).map(Option::unwrap_or_default)
    }

    /// The grants every table loaded now takes along. One whose address the node does not hold yet is left out: nobody
    /// could reach it either.
    pub(super) fn grants(&self, held: &Held) -> Vec<Grant> {
        let mut interfaces = BTreeMap::new();
        let mut out = Vec::new();
        for (tuple, left) in held.open(Utc::now()) {
            let holder = interfaces.entry(tuple.destination).or_insert_with(|| {
                (self.holder)(tuple.destination).unwrap_or_else(|error| {
                    tracing::warn!(%error, "cannot look up the interface of a grant");
                    None
                })
            });
            if let Some(interface) = holder {
                out.push(Grant {
                    interface: interface.clone(),
                    source: tuple.source,
                    destination: tuple.destination,
                    port: tuple.port,
                    left,
                });
            }
        }
        out
    }
}

impl<N: Kernel + Copy> HostFirewall<'_, N> {
    /// Changes the grants, one element for each tuple that opens or closes, and ends the connections of the tuples that
    /// `change` answers. When the kernel refuses, everything stays as it was.
    pub(super) fn change_grants(
        &self,
        change: impl FnOnce(&mut Held) -> Vec<Tuple>,
    ) -> Result<(), String> {
        let _turn = self.turn(confirm::TURN)?;
        let former = self.held_grants()?;
        let mut held = former.clone();
        // First: whoever releases a grant that ended by itself takes nothing from its connections.
        held.prune(Utc::now());
        let closed = change(&mut held);
        held.prune(Utc::now());
        if held == former {
            return Ok(());
        }
        let path = self.grants_path();
        if self.load()?.mode != Some(PolicyMode::Enforce) {
            return write_json(&path, &held);
        }
        let stored = self.settled(None)?;
        let revocation = if closed.is_empty() {
            None
        } else {
            Some(self.start_revoking(&stored)?)
        };
        write_json(&path, &held)?;
        let load = || {
            let firewall = self.confirmed_firewall(&stored);
            firewall.sync_grants().map_err(|error| error.to_string())
        };
        if let Err(error) = load() {
            return Err(match write_json(&path, &former).and_then(|()| load()) {
                Ok(_) => error,
                Err(restore) => format!("{error}; restore: {restore}"),
            });
        }
        if let Some(revocation) = revocation {
            self.revoke(&stored, &revocation, |flow| {
                closed.iter().any(|tuple| {
                    flow.source.ip() == tuple.source
                        && flow.addressed.ip() == tuple.destination
                        && flow.addressed.port() == tuple.port.get()
                })
            });
        }
        Ok(())
    }

    /// Gives `owner` exactly `tuples` until `end`. A shared host takes none.
    pub(super) fn grant(&self, owner: &str, tuples: &[Tuple], end: End) -> Result<(), String> {
        if self.held()?.mode != Some(PolicyMode::Enforce) {
            return Ok(());
        }
        self.change_grants(|held| held.hold(owner, tuples, end))
    }

    pub(super) fn release_grants(&self, gone: impl Fn(&str) -> bool) -> Result<(), String> {
        self.change_grants(|held| held.release(gone))
    }

    /// Settles the grants whose owners start with `all`. Those of the release that serves, whose owners start with `live`,
    /// become permanent, as `services` say when its record is there. When some of them let `web` in, the ones for another
    /// web node are left over from a move. Every other grant ends with its connections.
    pub(super) fn settle_grants(
        &self,
        all: &str,
        live: Option<&str>,
        web: Option<Ipv4Addr>,
        services: Option<&[(String, Tuple)]>,
    ) -> Result<(), String> {
        let enforced = self.held()?.mode == Some(PolicyMode::Enforce);
        self.change_grants(|held| {
            let open: Vec<_> = held
                .owners()
                .filter(|(owner, ..)| live.is_some_and(|live| owner.starts_with(live)))
                .map(|(owner, _, tuple)| (owner.to_owned(), tuple))
                .collect();
            let recorded = services.unwrap_or(&open);
            let to_web = |of: &[(String, Tuple)]| -> Vec<_> {
                let of = of.iter().filter(|(_, tuple)| Some(tuple.source) == web);
                of.cloned().collect()
            };
            // The record names the web node the release was bound to last, which can be another one than serves.
            let kept = [to_web(recorded), to_web(&open), recorded.to_vec()];
            let kept = kept.into_iter().find(|kept| !kept.is_empty());
            let kept = kept.unwrap_or_default();
            let mut closed = Vec::new();
            for (owner, tuple) in kept.iter().filter(|_| enforced) {
                closed.extend(held.hold(owner, &[*tuple], End::Settled));
            }
            closed.extend(held.release(|owner| {
                owner.starts_with(all) && !kept.iter().any(|(kept, _)| kept == owner)
            }));
            closed
        })
    }

    /// Takes over what a former run of the agent left: not the grants of its replica relays, whose sockets ended with it,
    /// and those of an agent from before grants. Of these only the split services stay, each as its release's record says,
    /// until the Hub settles them. A bulk offer is admitted again from its own file, and everyone else asks again.
    pub(super) fn take_over_grants(&self) -> Result<(), String> {
        self.take_over_from(&|id| split::release_folder(self.roles, id))
    }

    fn take_over_from(&self, releases: &dyn Fn(u64) -> PathBuf) -> Result<(), String> {
        let _turn = self.turn(confirm::TURN)?;
        let former = self.held_grants()?;
        let mut held = former.clone();
        held.release(|owner| owner.starts_with(REPLICA));
        let earlier = Path::new(&self.roles.state).join("lan_peers.json");
        let bytes = match fs::read(&earlier) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(format!("read {}: {error}", earlier.display())),
        };
        if let Some(bytes) = bytes {
            let digest = format!("{:x}", sha2::Sha256::digest(&bytes));
            if held.converted.as_ref() != Some(&digest) {
                let peers: BTreeMap<String, LanPeer> = serde_json::from_slice(&bytes)
                    .map_err(|error| format!("read {}: {error}", earlier.display()))?;
                let peers = peers
                    .into_iter()
                    .map(|(key, peer)| (key, (peer.source, peer.port)))
                    .collect();
                let taken = split::earlier_grants(releases, &peers)?;
                held.release(|owner| !taken.iter().any(|(kept, _)| kept == owner));
                for (owner, tuple) in &taken {
                    held.hold(owner, &[*tuple], End::Unsettled);
                }
                held.converted = Some(digest);
            }
        }
        held.prune(Utc::now());
        if held == former {
            return Ok(());
        }
        write_json(&self.grants_path(), &held)
    }
}

/// Lets each peer of `tuples` in for `owner` until `end`, and nobody else any more on its behalf. The node must hold the
/// addresses.
pub(crate) fn grant(
    settings: &roles::Settings,
    owner: &str,
    tuples: &[Tuple],
    end: End,
) -> Result<(), String> {
    HostFirewall::system(settings).grant(owner, tuples, end)
}

/// Ends what `owner` was granted, unless another owner needs the same.
pub(crate) fn release(settings: &roles::Settings, owner: &str) -> Result<(), String> {
    HostFirewall::system(settings).release_grants(|name| name == owner)
}

/// [`release`] for every owner that `gone` names.
pub(crate) fn release_all(
    settings: &roles::Settings,
    gone: impl Fn(&str) -> bool,
) -> Result<(), String> {
    HostFirewall::system(settings).release_grants(gone)
}

/// [`HostFirewall::settle_grants`].
pub(crate) fn settle(
    settings: &roles::Settings,
    all: &str,
    live: Option<&str>,
    web: Option<Ipv4Addr>,
    services: Option<&[(String, Tuple)]>,
) -> Result<(), String> {
    HostFirewall::system(settings).settle_grants(all, live, web, services)
}

/// Gives the grants whose address the node holds only now their elements.
pub(crate) fn refresh(settings: &roles::Settings) -> Result<(), String> {
    let host = HostFirewall::system(settings);
    if host.held()?.mode != Some(PolicyMode::Enforce) {
        return Ok(());
    }
    host.reload()
}

/// The node's own addresses that its peers dial, as the Hub's last snapshot names them.
pub(crate) fn peer_addresses(settings: &roles::Settings) -> BTreeSet<Ipv4Addr> {
    let held = HostFirewall::system(settings).held();
    held.map(|stored| stored.peer_addresses).unwrap_or_default()
}

/// Says that what the node keeps of the Hub's snapshot changed.
pub(super) fn kept() {
    KEPT.notify_waiters();
}

/// Resolves once the node keeps something else of the Hub's snapshot. It counts from the moment it is enabled.
pub(crate) fn changed() -> tokio::sync::futures::Notified<'static> {
    KEPT.notified()
}

#[cfg(test)]
#[path = "grants_tests.rs"]
mod tests;
