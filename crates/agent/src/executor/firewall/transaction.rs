//! One change of the firewall at a time, kept only once the Hub confirmed it.
//!
//! The confirmed table is saved as it was rendered ([`super::Rendered`]), because role marks and SSH ports change on the
//! node before the firewall follows: built from them again, a rejected table would come back. Boot and repair load it
//! with the Hub down.
//!
//! A table that differs is a candidate. It is recorded before the kernel changes ([`Candidates`]), loaded, and saved
//! once the node reached the Hub over a new connection ([`super::confirm`]). Without that the confirmed table comes back,
//! by the same process or by the next one that starts. Two kinds of change need no confirmation: temporary grants and
//! database listeners, which are kept in files of their own, and what a step that moves the node's own transport needs
//! ([`HostFirewall::moving`]), since the path to the Hub may not exist then.
//!
//! Every writer takes its turn through one lock file, the console's emergency commands included. Reading takes no lock.

use super::*;

/// Whether a candidate the Hub did not confirm before is tried again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Attempt {
    /// An order asks for it.
    Always,
    /// The agent acts by itself: it tries each candidate once.
    Once,
}

/// The candidates since the last confirmation, in `firewall/candidates.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Candidates {
    /// The one that is loaded, recorded before the kernel changed.
    waiting: Option<Waiting>,
    /// The tables that were tried and put back.
    reverted: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Waiting {
    table: String,
    /// Its mode: a candidate for a shared host also changes Orbit's own `ufw` rules.
    mode: PolicyMode,
}

pub(super) const UNCONFIRMED: &str = "firewall.unconfirmed";

/// The error of a table that was not kept.
pub(super) fn unconfirmed(why: impl std::fmt::Display) -> String {
    format!("{UNCONFIRMED}: the last confirmed firewall stays loaded: {why}")
}

type Loaded = (bool, Vec<String>);

impl<N: Copy> HostFirewall<'_, N> {
    fn candidates_path(&self) -> PathBuf {
        Path::new(&self.roles.state).join("firewall/candidates.json")
    }

    fn candidates(&self) -> Result<Candidates, String> {
        read_json(&self.candidates_path()).map(Option::unwrap_or_default)
    }

    /// `content` rendered with what the node's own facts say now.
    pub(super) fn rendered(&self, mut content: Stored, mode: PolicyMode) -> Stored {
        content.mode = Some(mode);
        let mut policy = self.facts(mode, &content);
        content.rendered = Some(Rendered {
            protected_wireguard_ports: std::mem::take(&mut policy.protected_wireguard_ports),
            policy,
            digest: content.digest(),
        });
        content
    }

    /// The table of the confirmed policy with the grants and the emergency opening the node holds now. A node whose mode
    /// was never known has none, and runs the coexistence table.
    pub(super) fn confirmed_firewall(&self, held: &Stored) -> Firewall<N> {
        match &held.rendered {
            Some(rendered) => {
                let policy = HostPolicy {
                    protected_wireguard_ports: rendered.protected_wireguard_ports.clone(),
                    ..rendered.policy.clone()
                };
                self.table_of(policy, held)
            }
            None => self.firewall(held.mode.unwrap_or_default(), held),
        }
    }

    /// Where the node stands with the table its facts ask for in `mode`.
    pub(super) fn standing(&self, held: &Stored, mode: PolicyMode) -> Option<Unconfirmed> {
        let candidates = self.candidates().unwrap_or_else(|error| {
            tracing::warn!(%error, "cannot read the firewall candidates");
            Candidates::default()
        });
        if candidates.waiting.is_some() {
            return Some(Unconfirmed::Waiting);
        }
        let wanted = self.rendered(held.clone(), mode).table();
        if wanted == held.table() {
            None
        } else if wanted.is_some_and(|table| candidates.reverted.contains(&table)) {
            Some(Unconfirmed::Reverted)
        } else {
            Some(Unconfirmed::Untried)
        }
    }

    /// This change's turn: no other one runs, in this process or another, until the answer is dropped.
    pub(super) fn turn(&self, wait: std::time::Duration) -> Result<orbit_host::FileLock, String> {
        let folder = Path::new(&self.roles.state).join("firewall");
        std::os::unix::fs::DirBuilderExt::mode(fs::DirBuilder::new().recursive(true), 0o700)
            .create(&folder)
            .map_err(|error| format!("firewall.store_failed: {}: {error}", folder.display()))?;
        let path = folder.join("lock");
        orbit_host::lock_exclusive(
            &orbit_host::NodeSystem::new(),
            &path.to_string_lossy(),
            wait,
        )
        .map_err(|failure| match failure.code {
            "host.lock_busy" => {
                "firewall.busy: another firewall change is still running".to_owned()
            }
            _ => format!("firewall.store_failed: {failure}"),
        })
    }
}

impl<N: Observer + Copy> HostFirewall<'_, N> {
    /// What the node confirmed last. A candidate that a crash or a restart cut off is put back first. A node without a
    /// confirmed policy takes the one its facts give once its mode is known: there is nothing to go back to yet.
    pub(super) fn settled(&self, probed: Option<PolicyMode>) -> Result<Stored, String> {
        let mut held = self.load()?;
        if held.rendered.is_none() {
            let Some(mode) = held.mode.or(probed) else {
                return Ok(held);
            };
            held.transport_ports = held.transport_ports.or(self.roles.firewall_ports);
            held = self.rendered(held, mode);
            self.hold(&held)?;
        }
        let mut candidates = self.candidates()?;
        if let Some(waiting) = candidates.waiting.take() {
            tracing::warn!("a firewall change was cut off before the Hub confirmed it");
            self.put_back(&held, waiting.mode)?;
            candidates.reverted.insert(waiting.table);
            write_json(&self.candidates_path(), &candidates)?;
        }
        Ok(held)
    }

    /// Loads the confirmed table, and saves it.
    pub(super) fn hold(&self, stored: &Stored) -> Result<Loaded, String> {
        let loaded = self.load_table(stored)?;
        self.keep(stored)?;
        Ok(loaded)
    }

    /// Makes `stored` the kernel's table and, on a shared host, its Cluster LAN rules Orbit's own in `ufw`. Answers
    /// whether anything changed, and what `ufw` had to say.
    pub(super) fn load_table(&self, stored: &Stored) -> Result<Loaded, String> {
        let mut changed = self
            .confirmed_firewall(stored)
            .sync()
            .map_err(|error| error.to_string())?;
        let mut diagnostics = Vec::new();
        if stored.mode == Some(PolicyMode::Coexist) {
            let ufw = (self.sync_ufw_cluster_lan)(&self.roles.prefix, &stored.cluster_lan)?;
            for diagnostic in &ufw.diagnostics {
                tracing::warn!("{diagnostic}");
            }
            changed |= ufw.changed;
            diagnostics = ufw.diagnostics;
        }
        Ok((changed, diagnostics))
    }

    /// Brings the `confirmed` table and files back after a candidate of `mode`.
    fn put_back(&self, confirmed: &Stored, mode: PolicyMode) -> Result<(), String> {
        self.load_table(confirmed)?;
        if mode == PolicyMode::Coexist && confirmed.mode != Some(PolicyMode::Coexist) {
            (self.sync_ufw_cluster_lan)(&self.roles.prefix, &confirmed.cluster_lan)?;
        }
        self.keep(confirmed)
    }

    /// The content `sent` leaves the node with, once it is newer than what the node holds.
    fn content(&self, confirmed: &Stored, sent: &Sent) -> Result<Stored, ActionError> {
        let mut next = confirmed.clone();
        match sent {
            Sent::Snapshot(snapshot) if confirmed.is_older_than(snapshot)? => {
                next = confirmed.with(snapshot)?;
            }
            Sent::Ports(ports) if confirmed.revision == 0 => next.transport_ports = Some(*ports),
            Sent::Snapshot(_) | Sent::Ports(_) | Sent::Nothing => {}
        }
        next.transport_ports = next.transport_ports.or(self.roles.firewall_ports);
        Ok(next)
    }

    /// Projects the node's firewall as `sent`, `mode` and the node's facts change it.
    pub(super) fn change(
        &self,
        sent: &Sent,
        mode: Option<PolicyMode>,
        attempt: Attempt,
    ) -> Result<bool, String> {
        let confirmed = self.settled(mode)?;
        let next = self
            .content(&confirmed, sent)
            .map_err(|error| error.to_string())?;
        let Some(mode) = mode.or(confirmed.mode) else {
            if *sent != Sent::Nothing {
                return Err("firewall.mode_unknown: cannot apply new transport ports".into());
            }
            return self.wait_for_mode(&next);
        };
        // Docker can keep its LAN listeners across a firewall mode change.
        if mode == PolicyMode::Coexist
            && confirmed.mode != Some(PolicyMode::Coexist)
            && !self.lan_databases()?.is_empty()
        {
            return Err("firewall.lan_databases_active: remove managed database LAN binds before switching to coexistence".into());
        }
        let next = self.rendered(next, mode);
        let tried = || -> Result<bool, String> {
            let reverted = self.candidates()?.reverted;
            Ok(next.table().is_some_and(|table| reverted.contains(&table)))
        };
        if attempt == Attempt::Once && next.table() != confirmed.table() && tried()? {
            self.load_table(&confirmed)?;
            return Err(unconfirmed(
                "the Hub did not confirm this change before; converge the node to try it again",
            ));
        }
        self.transact(&confirmed, &next).map(|(changed, _)| changed)
    }

    /// Without a mode, a node with no table gets the coexistence one, and one with a table keeps it.
    pub(super) fn wait_for_mode(&self, held: &Stored) -> Result<bool, String> {
        let firewall = self.confirmed_firewall(held);
        let present = self
            .netfilter
            .read(&firewall.table)
            .map_err(|error| error.to_string())?
            .present;
        let changed = !present && firewall.sync().map_err(|error| error.to_string())?;
        self.keep(held)?;
        Ok(changed)
    }

    /// Loads the table of `next` and keeps it once the Hub confirmed it. It is kept whole or not at all: when a part
    /// fails, the table and the files of `confirmed` come back, so the revision the node reports is always the one its
    /// table comes from. A table equal to the confirmed one needs no confirmation.
    pub(super) fn transact(&self, confirmed: &Stored, next: &Stored) -> Result<Loaded, String> {
        let candidate = next.table().filter(|_| next.table() != confirmed.table());
        let Some(table) = candidate else {
            return self
                .hold(next)
                .map_err(|error| self.failed(confirmed, next, error));
        };
        let mut candidates = self.candidates()?;
        let Some(applied) = next.applied() else {
            candidates.reverted.insert(table);
            write_json(&self.candidates_path(), &candidates)?;
            return Err(unconfirmed(
                "the Hub confirms a snapshot, and this node has yet to receive one",
            ));
        };
        candidates.waiting = Some(Waiting {
            table: table.clone(),
            mode: next.mode.unwrap_or_default(),
        });
        write_json(&self.candidates_path(), &candidates)?;
        let kept = self.load_table(next).and_then(|loaded| {
            (self.confirm)(applied).map_err(unconfirmed)?;
            self.keep(next)?;
            Ok(loaded)
        });
        let (outcome, candidates) = match kept {
            Ok(loaded) => (Ok(loaded), Candidates::default()),
            Err(error) => {
                candidates.waiting = None;
                candidates.reverted.insert(table);
                (Err(self.failed(confirmed, next, error)), candidates)
            }
        };
        // The table and its files are settled by now. A record left behind is settled by the next change.
        if let Err(error) = write_json(&self.candidates_path(), &candidates) {
            tracing::warn!(%error, "cannot record how the firewall change ended");
        }
        outcome
    }

    /// Puts `confirmed` back after `next` failed with `error`.
    fn failed(&self, confirmed: &Stored, next: &Stored, error: String) -> String {
        match self.put_back(confirmed, next.mode.unwrap_or_default()) {
            Ok(()) => error,
            Err(restore) => format!("{error}; restore: {restore}"),
        }
    }

    /// Runs a `step` that moves the node's own transport: a hub switch, or a new `WireGuard` listener. The path to the
    /// Hub may not exist inside it, so what the step needs is loaded on top of the confirmed policy when the step calls
    /// for it, and is confirmed once the step succeeds. Nothing else in `sent`, or that changed on the node, comes
    /// along: that needs the Hub's confirmation afterwards.
    pub(super) fn moving<T>(
        &self,
        sent: &Sent,
        step: impl FnOnce(&mut dyn FnMut() -> Result<(), String>) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut moved = None;
        let done = step(&mut || {
            let turn = self.turn(confirm::TURN)?;
            let confirmed = self.settled(None)?;
            let content = self
                .content(&confirmed, sent)
                .map_err(|error| error.to_string())?;
            if confirmed.mode.is_none() {
                return self.wait_for_mode(&confirmed).map(drop);
            }
            let next = self.with_transport_of(&confirmed, &content);
            // Recorded first, so that a step that fails halfway puts back what it loaded.
            let (_, _, next) = moved.insert((turn, confirmed, next));
            self.load_table(next).map(drop)
        });
        match (done, moved) {
            (Ok(done), Some((_turn, confirmed, next))) => self
                .keep(&next)
                .map(|()| done)
                .map_err(|error| self.failed(&confirmed, &next, error)),
            (Err(error), Some((_turn, confirmed, next))) => {
                Err(self.failed(&confirmed, &next, error))
            }
            (done, None) => done,
        }
    }

    /// The confirmed policy with the `WireGuard` interface and listeners, and so the forwarding between its peers, that
    /// `content` and the node's facts give.
    fn with_transport_of(&self, confirmed: &Stored, content: &Stored) -> Stored {
        let mut next = confirmed.clone();
        if let Some(rendered) = &mut next.rendered
            && rendered.policy.mode == PolicyMode::Enforce
        {
            let facts = self.facts(PolicyMode::Enforce, content);
            rendered.policy.wireguard_interface = facts.wireguard_interface;
            rendered.policy.wireguard_ports = facts.wireguard_ports;
            rendered.protected_wireguard_ports = facts.protected_wireguard_ports;
        }
        next
    }
}
