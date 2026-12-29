//! Who may reach one of the node's own addresses and ports for now, and until when.
//!
//! `firewall/grants.json` keeps each tuple of source, destination and port with its owners, since two transfers can need
//! the same one. The kernel holds one element for it ([`orbit_firewall::policy::grants`]), until the end of the owner that
//! needs it longest. It goes early only when the last owner releases it. The interface is the one that holds the
//! destination, looked up each time.
//!
//! When the node's addresses change, an owner asks for others and leaves the former tuples behind. That is no release: they
//! close for new connections, and the ones that run go on until their owner releases them ([`End::Moved`]).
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
use orbit_firewall::Failure;
use orbit_firewall::policy::grants::{self, Grant};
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

impl Tuple {
    fn on(self, interface: Option<String>, end: Option<grants::End>) -> Grant {
        Grant {
            interface,
            source: self.source,
            destination: self.destination,
            port: self.port,
            end,
        }
    }

    fn is_of(&self, grant: &Grant) -> bool {
        let of = (grant.source, grant.destination, grant.port);
        (self.source, self.destination, self.port) == of
    }
}

/// When an owner's need ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum End {
    Until(DateTime<Utc>),
    /// As [`Self::Until`], but its owner reaches the node at another address by now. It lets nobody in.
    Moved(DateTime<Utc>),
    /// The Hub has yet to say whether the release it belongs to serves.
    Unsettled,
    /// It belongs to the release that serves.
    Settled,
}

impl End {
    fn passed(self, now: DateTime<Utc>) -> bool {
        matches!(self, Self::Until(until) | Self::Moved(until) if until <= now)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
    #[serde(flatten)]
    tuple: Tuple,
    owners: BTreeMap<String, End>,
    /// The interface it was open on, once an owner left it behind ([`End::Moved`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    moved_from: Option<String>,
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
    /// Gives `owner` exactly `tuples` until `end`. A former tuple of its with an end of its own is left behind
    /// ([`End::Moved`]). Answers the others that nobody owns any more.
    pub(super) fn hold(&mut self, owner: &str, tuples: &[Tuple], end: End) -> Vec<Tuple> {
        for &tuple in tuples {
            let at = self.grants.iter().position(|held| held.tuple == tuple);
            let at = at.unwrap_or_else(|| {
                self.grants.push(Record {
                    tuple,
                    owners: BTreeMap::new(),
                    moved_from: None,
                });
                self.grants.len() - 1
            });
            self.grants[at].owners.insert(owner.to_owned(), end);
        }
        for held in &mut self.grants {
            if let Some(end) = held.owners.get_mut(owner)
                && let End::Until(until) = *end
                && !tuples.contains(&held.tuple)
            {
                *end = End::Moved(until);
            }
        }
        self.drop_owners(|name, tuple, end| {
            name == owner && !tuples.contains(tuple) && !matches!(end, End::Moved(_))
        })
    }

    /// Keeps the interface of each tuple that an owner just left behind, where `live` has it.
    fn note_moved(&mut self, live: impl Fn(&Grant) -> Option<String>) {
        for held in &mut self.grants {
            let mut ends = held.owners.values();
            if !ends.any(|end| matches!(end, End::Moved(_))) {
                held.moved_from = None;
            } else if held.moved_from.is_none() {
                held.moved_from = live(&held.tuple.on(None, None));
            }
        }
    }

    fn moved_from(&self, tuple: Tuple) -> Option<String> {
        let mut grants = self.grants.iter();
        let held = grants.find(|held| held.tuple == tuple)?;
        held.moved_from.clone()
    }

    /// Says that another release than the settled one may serve from now on, for the owners that start with `all`.
    fn unsettle(&mut self, all: &str) {
        for held in &mut self.grants {
            for (owner, end) in &mut held.owners {
                if owner.starts_with(all) && *end == End::Settled {
                    *end = End::Unsettled;
                }
            }
        }
    }

    /// Takes the owners that `gone` names off every tuple. Answers the tuples that nobody owns any more.
    pub(super) fn release(&mut self, gone: impl Fn(&str) -> bool) -> Vec<Tuple> {
        self.drop_owners(|owner, _, _| gone(owner))
    }

    fn drop_owners(&mut self, gone: impl Fn(&str, &Tuple, End) -> bool) -> Vec<Tuple> {
        let mut left = Vec::new();
        self.grants.retain_mut(|held| {
            let tuple = held.tuple;
            held.owners.retain(|owner, end| !gone(owner, &tuple, *end));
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

    /// The tuples that are open at `now`, each with its end.
    fn open(&self, now: DateTime<Utc>) -> Vec<(Tuple, Option<grants::End>)> {
        let mut out = Vec::new();
        for held in &self.grants {
            let mut last = None;
            let mut stays = false;
            for end in held.owners.values() {
                match end {
                    End::Until(until) => last = last.max(Some(*until)),
                    End::Unsettled | End::Settled => stays = true,
                    End::Moved(_) => {}
                }
            }
            if stays {
                out.push((held.tuple, None));
            } else if let Some(until) = last
                && let Ok(left) = (until - now).to_std()
                && !left.is_zero()
            {
                let at_ms = until.timestamp_millis();
                out.push((held.tuple, Some(grants::End { at_ms, left })));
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

    /// The Instances with a grant that is no more, or not yet, known to belong to the release that serves.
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

    /// The grants every table loaded now takes along. One whose address no interface holds yet is left out: nobody could
    /// reach it either. When a lookup fails, that says nothing about its address, so the grant goes along without an
    /// interface and stays where the kernel has it. What is left out or waits comes with the agent's next repair
    /// ([`HostFirewall::lacks_grants`]).
    pub(super) fn grants(&self, held: &Held) -> Vec<Grant> {
        let mut interfaces = BTreeMap::new();
        let mut out = Vec::new();
        for (tuple, end) in held.open(Utc::now()) {
            let found = interfaces.entry(tuple.destination).or_insert_with(|| {
                (self.holder)(tuple.destination)
                    .inspect_err(|error| {
                        tracing::warn!(address = %tuple.destination, %error, "cannot find out which interface holds an address");
                    })
                    .map_err(drop)
            });
            match found {
                Ok(None) => {}
                Ok(interface) => out.push(tuple.on(interface.clone(), end)),
                Err(()) => out.push(tuple.on(None, end)),
            }
        }
        out
    }
}

/// What a change of the grants does beyond the record.
#[derive(Default)]
pub(super) struct Changed {
    /// The tuples that nobody owns any more. Their connections end.
    closed: Vec<Tuple>,
    /// The tuples that somebody asks for. The change fails when it cannot tell where to open one.
    asked: Vec<Tuple>,
}

impl<N: Kernel + Copy> HostFirewall<'_, N> {
    /// Changes the grants, one element for each tuple that opens or closes, and ends the connections of those that close.
    /// When the kernel refuses, or a grant that is asked for cannot be placed, everything stays as it was.
    pub(super) fn change_grants(
        &self,
        change: impl FnOnce(&mut Held) -> Changed,
    ) -> Result<(), String> {
        let _turn = self.turn(confirm::TURN)?;
        let former = self.held_grants()?;
        let mut held = former.clone();
        // First: whoever releases a grant that ended by itself takes nothing from its connections.
        held.prune(Utc::now());
        let Changed { closed, asked } = change(&mut held);
        held.prune(Utc::now());
        if held == former {
            return Ok(());
        }
        let path = self.grants_path();
        if self.load()?.mode != Some(PolicyMode::Enforce) {
            return write_json(&path, &held);
        }
        let stored = self.settled(None)?;
        let text = |error: Failure| error.to_string();
        let live = self.live(&stored)?;
        let opened = self.grants(&held);
        for grant in &opened {
            let unknown = grant.interface.is_none() && grant.interface_in(&live.elements).is_none();
            if unknown && asked.iter().any(|tuple| tuple.is_of(grant)) {
                return Err(format!(
                    "network.read_failed: cannot find out which interface holds {}",
                    grant.destination
                ));
            }
        }
        held.note_moved(|grant| grant.interface_in(&live.elements));
        let gone: Vec<Grant> = closed
            .into_iter()
            .filter_map(|tuple| {
                // Its connections came in where the kernel had it, whatever the node's network says now.
                let grant = tuple.on(None, None);
                let interface = grant.interface_in(&live.elements);
                let interface = interface.or_else(|| former.moved_from(tuple));
                interface.map(|interface| tuple.on(Some(interface), None))
            })
            .collect();
        if !gone.is_empty() {
            // One that was left behind lets nobody in any more, but once did.
            let before = live.with_grants(&gone).map_err(text)?;
            let after = live.without_grants(&gone).map_err(text)?;
            self.start_revoking(before, after)?;
        }
        write_json(&path, &held)?;
        let load = |grants| {
            let mut firewall = self.confirmed_firewall(&stored);
            firewall.grants = grants;
            firewall.sync_grants().map_err(text)
        };
        if let Err(error) = load(opened) {
            let undone = write_json(&path, &former).and_then(|()| load(self.grants(&former)));
            return Err(match undone {
                Ok(_) => error,
                Err(restore) => format!("{error}; restore: {restore}"),
            });
        }
        // Also what an earlier change left unfinished.
        self.revoke(&stored);
        Ok(())
    }

    /// Whether the kernel lacks a grant it could hold by now ([`orbit_firewall::store::Firewall::lacks_grants`]). Only an
    /// element is missing then, and the agent's repair adds it.
    pub(super) fn lacks_grants(&self) -> Result<bool, String> {
        let stored = self.held()?;
        if stored.mode != Some(PolicyMode::Enforce)
            || self.held_grants()?.open(Utc::now()).is_empty()
        {
            return Ok(false);
        }
        let firewall = self.confirmed_firewall(&stored);
        firewall.lacks_grants().map_err(|error| error.to_string())
    }

    /// Takes back that the grants whose owners start with `all` belong to the release that serves: another one is about to.
    /// Until the Hub settles them again they stay open, and the node reports them.
    pub(super) fn unsettle_grants(&self, all: &str) -> Result<(), String> {
        self.change_grants(|held| {
            held.unsettle(all);
            Changed::default()
        })
    }

    /// Gives `owner` exactly `tuples` until `end`. A shared host takes none.
    pub(super) fn grant(&self, owner: &str, tuples: &[Tuple], end: End) -> Result<(), String> {
        if self.held()?.mode != Some(PolicyMode::Enforce) {
            return Ok(());
        }
        self.change_grants(|held| Changed {
            closed: held.hold(owner, tuples, end),
            asked: tuples.to_vec(),
        })
    }

    pub(super) fn release_grants(&self, gone: impl Fn(&str) -> bool) -> Result<(), String> {
        self.change_grants(|held| Changed {
            closed: held.release(gone),
            asked: Vec::new(),
        })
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
            let asked = kept.into_iter().map(|(_, tuple)| tuple).collect();
            Changed { closed, asked }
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

/// [`HostFirewall::unsettle_grants`].
pub(crate) fn unsettle(settings: &roles::Settings, all: &str) -> Result<(), String> {
    HostFirewall::system(settings).unsettle_grants(all)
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
