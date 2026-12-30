//! Ends the connections that lost their access.
//!
//! The table lets every established connection go on, so a change of it takes nothing from those it once let in. After a
//! confirmed change and after an early release, the agent has the kernel forget the ones that the change took the access
//! from and that no exposure, operator rule or other grant admits any more ([`orbit_firewall::conntrack`]). A grant that
//! ended by itself, or a closed emergency opening, ends no connection, now or with a later change.
//!
//! [`Pending`] is on record before the access goes, and until its connections are gone: the table before and after the
//! change, and from the moment the kernel's connections could be read, those that lost their access, each by its id. When
//! the kernel fails at that, or the agent stops in between, the new table stays, the node reports it, and the next start,
//! change or repair goes on with exactly these. One that was let in again meanwhile stays.

use std::net::SocketAddr;

use orbit_firewall::Failure;
use orbit_firewall::conntrack::{Connections, Flow, refused};
use orbit_firewall::policy::HostPolicy;
use orbit_firewall::store::{Live, Netfilter};

use super::*;

/// What the agent needs of the kernel: the tables, and the connections they let in.
pub(crate) trait Kernel: Observer + Connections {}

impl<N: Observer + Connections> Kernel for N {}

/// Both ends of a TCP connection, the node's own first.
pub(crate) type Ends = (SocketAddr, SocketAddr);

/// The access that went, in `firewall/revoking.json` until its connections are gone.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Pending {
    /// Connections that lost their access.
    flows: Vec<Flow>,
    /// Changes that took access away, while the kernel's connections could not be read yet.
    changes: Vec<Change>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Change {
    before: Live,
    /// The table right after it, with everyone in it who was let in for a while since. Those lost nothing by this change.
    after: Live,
}

fn text(error: Failure) -> String {
    error.to_string()
}

/// The table the kernel holds once it took `firewall`. It was read back when it was loaded, so this needs no other look.
pub(super) fn loaded<N>(firewall: &Firewall<N>) -> Result<Live, String> {
    let (ruleset, _) = firewall.plan().map_err(text)?;
    Ok(ruleset.as_ref().map(Live::from).unwrap_or_default())
}

impl<N: Copy> HostFirewall<'_, N> {
    fn revoking_path(&self) -> PathBuf {
        Path::new(&self.roles.state).join("firewall/revoking.json")
    }

    /// Whether connections that lost their access may still run.
    pub(super) fn is_revoking(&self) -> bool {
        self.revoking_path().exists()
    }
}

impl<N: Kernel + Copy> HostFirewall<'_, N> {
    /// The table as the kernel holds it now.
    pub(super) fn live(&self, stored: &Stored) -> Result<Live, String> {
        let table = self.confirmed_firewall(stored).table;
        Netfilter::read(&self.netfilter, &table).map_err(text)
    }

    /// Records that a change takes away what `before` admits and `after` does not. [`Self::revoke`] ends it.
    pub(super) fn start_revoking(&self, before: Live, after: Live) -> Result<(), String> {
        let path = self.revoking_path();
        let mut pending: Pending = read_json(&path)?.unwrap_or_default();
        pending.changes.push(Change { before, after });
        write_json(&path, &pending)
    }

    /// [`Self::start_revoking`] for a new table in place of `before`. It carries every temporary element along, so one that
    /// is gone by now ended by itself.
    pub(super) fn start_replacing(&self, before: Live, mut after: Live) -> Result<(), String> {
        after.let_in(&before);
        self.start_revoking(before, after)
    }

    /// Ends the connections of every change on record, once `stored` is the confirmed policy and loaded. Answers why some
    /// may still run: the table is the new one all the same.
    pub(super) fn revoke(&self, stored: &Stored) -> Option<String> {
        let path = self.revoking_path();
        let ended = read_json(&path).and_then(|pending| match pending {
            Some(pending) => self.end(stored, pending),
            None => Ok(()),
        });
        let error = ended.err()?;
        tracing::warn!(%error, "connections that lost their access may still run; the next change, repair or start tries again");
        Some(error)
    }

    fn end(&self, stored: &Stored, mut pending: Pending) -> Result<(), String> {
        let path = self.revoking_path();
        // On a shared host `ufw` decides, and ends nothing either.
        if stored.mode == Some(PolicyMode::Enforce) {
            let firewall = self.confirmed_firewall(stored);
            if let Err(error) = self.identify(&firewall.policy, &mut pending) {
                if let Ok(loaded) = loaded(&firewall) {
                    for change in &mut pending.changes {
                        change.after.let_in(&loaded);
                    }
                    write_json(&path, &pending)?;
                }
                return Err(error);
            }
            // From here on a connection is known by itself, whatever is let in or ends later.
            write_json(&path, &pending)?;
            let ended = self.still_refused(&firewall, pending.flows)?;
            pending.flows = ended;
            write_json(&path, &pending)?;
            tracing::info!(
                connections = pending.flows.len(),
                "ending connections that lost their access"
            );
            self.netfilter.end(&pending.flows).map_err(text)?;
        }
        fs::remove_file(&path)
            .map_err(|error| format!("firewall.store_failed: {}: {error}", path.display()))
    }

    /// Turns the changes on record into the connections they took the access from.
    fn identify(&self, host: &HostPolicy, pending: &mut Pending) -> Result<(), String> {
        if pending.changes.is_empty() {
            return Ok(());
        }
        let flows = self.netfilter.flows().map_err(text)?;
        let mut paths = self.netfilter.paths().map_err(text)?;
        let mut found = Vec::new();
        for Change { before, after } in &pending.changes {
            let lost = refused(flows.clone(), host, Some(before), after, &mut *paths);
            found.extend(lost.map_err(text)?);
        }
        for flow in found {
            if !pending.flows.contains(&flow) {
                pending.flows.push(flow);
            }
        }
        pending.changes.clear();
        Ok(())
    }

    /// Those of `flows` that the loaded table does not let in again, without the agent's own connections to the Hub: the
    /// kernel can have taken one up at one of the Hub's packets, and then calls the Hub its client.
    fn still_refused(&self, firewall: &Firewall<N>, flows: Vec<Flow>) -> Result<Vec<Flow>, String> {
        if flows.is_empty() {
            return Ok(flows);
        }
        let now = Netfilter::read(&self.netfilter, &firewall.table).map_err(text)?;
        let mut paths = self.netfilter.paths().map_err(text)?;
        let mut ended = refused(flows, &firewall.policy, None, &now, &mut *paths).map_err(text)?;
        if !ended.is_empty() {
            let hub = (self.to_hub)()?;
            ended.retain(|flow| !hub.contains(&(flow.addressed, flow.source)));
        }
        Ok(ended)
    }
}

/// This process's own connections to the Hub's broker.
pub(super) fn to_hub() -> Result<BTreeSet<Ends>, String> {
    let Some(port) = confirm::hub_port()? else {
        return Ok(BTreeSet::new());
    };
    let until = Instant::now() + std::time::Duration::from_secs(5);
    let own = listeners::connected(Path::new("/proc/self"), until)
        .map_err(|error| format!("cannot read the agent's own connections: {error}"))?;
    Ok(own
        .into_iter()
        .filter(|(_, remote)| remote.port() == port)
        .collect())
}
