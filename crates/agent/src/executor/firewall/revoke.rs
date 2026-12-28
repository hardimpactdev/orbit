//! Ends the connections that lost their access.
//!
//! The table lets every established connection go on, so a change of it takes nothing from those it once let in. After a
//! confirmed change and after an early release, the agent has the kernel forget the ones that no exposure, operator rule or
//! other grant admits any more ([`orbit_firewall::conntrack`]). Only what this change closed counts: a grant that ended by
//! itself, or a closed emergency opening, ends no connection, now or with a later change.
//!
//! [`Candidates::revoking`] is on record before the access goes, and until its connections are gone. When the kernel fails
//! at that, or the agent stops in between, the new table stays, the node reports it, and the next start or change goes on.
//! What the table admitted before is not known by then, so everything counts that it refuses now.

use std::net::SocketAddr;

use orbit_firewall::conntrack::{Connections, Flow, refused};
use orbit_firewall::store::{Live, Netfilter};

use super::*;

/// What the agent needs of the kernel: the tables, and the connections they let in.
pub(crate) trait Kernel: Observer + Connections {}

impl<N: Observer + Connections> Kernel for N {}

/// Both ends of a TCP connection, the node's own first.
pub(crate) type Ends = (SocketAddr, SocketAddr);

/// What a change that takes access away starts from. None for `before` when an earlier one is unfinished.
pub(super) struct Revocation {
    before: Option<Live>,
}

impl<N: Kernel + Copy> HostFirewall<'_, N> {
    /// Records that access is about to go, with the table that still admits it. Taken before the kernel changes.
    pub(super) fn start_revoking(&self, confirmed: &Stored) -> Result<Revocation, String> {
        let revocation = self.look_before(confirmed)?;
        self.record(|candidates| candidates.revoking = true)?;
        Ok(revocation)
    }

    /// The first half of [`Self::start_revoking`], for a change that is not confirmed yet.
    pub(super) fn look_before(&self, confirmed: &Stored) -> Result<Revocation, String> {
        let before = if self.candidates()?.revoking {
            None
        } else {
            let table = self.confirmed_firewall(confirmed).table;
            Some(Netfilter::read(&self.netfilter, &table).map_err(|error| error.to_string())?)
        };
        Ok(Revocation { before })
    }

    /// Ends the connections among those that `closed` names which lost their access. Answers why some may still run: the
    /// table is the new one all the same.
    pub(super) fn revoke(
        &self,
        stored: &Stored,
        revocation: &Revocation,
        closed: impl Fn(&Flow) -> bool,
    ) -> Option<String> {
        let before = revocation.before.as_ref();
        let ended = self
            .end_refused(stored, before, |flow| before.is_none() || closed(flow))
            .and_then(|()| self.record(|candidates| candidates.revoking = false));
        let error = ended.err()?;
        tracing::warn!(%error, "connections that lost their access may still run; the next change or start tries again");
        Some(error)
    }

    /// Goes on with what an earlier change or run left unfinished.
    pub(super) fn finish_revoking(&self, stored: &Stored) {
        match self.candidates() {
            Ok(candidates) if candidates.revoking => {
                self.revoke(stored, &Revocation { before: None }, |_| true);
            }
            Ok(_) => {}
            Err(error) => tracing::warn!(%error, "cannot read the firewall candidates"),
        }
    }

    fn end_refused(
        &self,
        stored: &Stored,
        before: Option<&Live>,
        closed: impl Fn(&Flow) -> bool,
    ) -> Result<(), String> {
        // On a shared host `ufw` decides, and ends nothing either.
        if stored.mode != Some(PolicyMode::Enforce) {
            return Ok(());
        }
        let text = |error: orbit_firewall::Failure| error.to_string();
        let firewall = self.confirmed_firewall(stored);
        let now = Netfilter::read(&self.netfilter, &firewall.table).map_err(text)?;
        let mut flows = self.netfilter.flows().map_err(text)?;
        flows.retain(closed);
        if flows.is_empty() {
            return Ok(());
        }
        let mut paths = self.netfilter.paths().map_err(text)?;
        let mut ended =
            refused(flows, &firewall.policy, before, &now, &mut *paths).map_err(text)?;
        if ended.is_empty() {
            return Ok(());
        }
        // The kernel can have taken it up at one of the Hub's packets, and then calls the Hub its client.
        let hub = (self.to_hub)()?;
        ended.retain(|flow| !hub.contains(&(flow.addressed, flow.source)));
        tracing::info!(
            connections = ended.len(),
            "ending connections that lost their access"
        );
        self.netfilter.end(&ended).map_err(text)
    }
}

/// This process's own connections to the Hub's broker.
pub(super) fn to_hub() -> Result<BTreeSet<Ends>, String> {
    let port = confirm::hub_port()?;
    let until = Instant::now() + std::time::Duration::from_secs(5);
    let own = listeners::connected(Path::new("/proc/self"), until)
        .map_err(|error| format!("cannot read the agent's own connections: {error}"))?;
    Ok(own
        .into_iter()
        .filter(|(_, remote)| remote.port() == port)
        .collect())
}
