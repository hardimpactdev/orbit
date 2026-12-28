//! One change of the firewall at a time, kept only once the Hub confirmed it.
//!
//! The confirmed table is saved as it was rendered ([`super::Rendered`]), because role marks and SSH ports change on the
//! node before the firewall follows: built from them again, a rejected table would come back. Boot and repair load it
//! with the Hub down.
//!
//! A table that differs is a candidate. It is recorded before the kernel changes ([`Candidates`]), loaded, and saved
//! once the node reached the Hub over a new connection ([`super::confirm`]). Without that the confirmed table comes back,
//! by the same process or by the next one that starts. The time for all of it starts before the kernel changes, so work
//! on `ufw` leaves less of it for the Hub. Two kinds of change need no confirmation: temporary grants and database
//! listeners, which are kept in files of their own, and what a step that moves the node's own transport needs
//! ([`HostFirewall::moving`]), since the path to the Hub may not exist then.
//!
//! Each order changes its own part ([`Part`]). Facts of the node that were put back stay on record by what they ask of
//! the table ([`Facts::identity`]), so no other order and no repair brings them in by the way.
//!
//! Every writer takes its turn through one lock file, the console's emergency commands included. Reading takes no lock.

use std::time::{Duration, Instant};

use super::facts::{Moved, Part};
use super::*;

/// What was tried since the node's facts were last confirmed, in `firewall/candidates.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Candidates {
    /// The table that is loaded, recorded before the kernel changed.
    waiting: Option<Waiting>,
    /// The facts that were put back, each by its identity. Only an order about the node tries them again.
    reverted: BTreeSet<String>,
    /// An order changes the node's roles step by step. It says what they asked for before, and one that was cut off
    /// leaves this behind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ordering: Option<String>,
    /// The confirmed policy is being saved, in more than one file. `rules.json` comes last and alone counts until then.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) keeping: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Waiting {
    /// Its mode: a candidate for a shared host also changes Orbit's own `ufw` rules.
    mode: PolicyMode,
    /// The node's facts, when the table follows a change of them.
    facts: Option<String>,
}

/// The error of a table that was not kept.
pub(super) fn unconfirmed(why: impl std::fmt::Display) -> String {
    format!("firewall.unconfirmed: the last confirmed firewall stays loaded: {why}")
}

/// `content` rendered on `facts`.
pub(super) fn render(mut content: Stored, facts: Facts, moved: Option<Moved>) -> Stored {
    let mut policy = facts.policy(content.transport_ports, moved);
    policy.cluster_lan_allows.clone_from(&content.cluster_lan);
    content.mode = Some(facts.mode());
    content.rendered = Some(Rendered {
        protected_wireguard_ports: std::mem::take(&mut policy.protected_wireguard_ports),
        policy,
        digest: content.digest(),
        facts,
        moved,
    });
    content
}

type Loaded = (bool, Vec<String>);

impl<N: Copy> HostFirewall<'_, N> {
    fn candidates_path(&self) -> PathBuf {
        Path::new(&self.roles.state).join("firewall/candidates.json")
    }

    pub(super) fn candidates(&self) -> Result<Candidates, String> {
        read_json(&self.candidates_path()).map(Option::unwrap_or_default)
    }

    /// Changes the record of candidates, and writes it only then.
    pub(super) fn record(&self, change: impl FnOnce(&mut Candidates)) -> Result<(), String> {
        let before = self.candidates()?;
        let mut after = before.clone();
        change(&mut after);
        if after == before {
            return Ok(());
        }
        write_json(&self.candidates_path(), &after)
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
        let node = self.facts(mode);
        let identity = node.identity();
        let moved = held.rendered.as_ref().and_then(|rendered| rendered.moved);
        if render(held.clone(), node, moved).table() == held.table() {
            None
        } else if candidates.reverted.contains(&identity) {
            Some(Unconfirmed::Reverted)
        } else {
            Some(Unconfirmed::Untried)
        }
    }

    /// This change's turn: no other one runs, in this process or another, until the answer is dropped.
    pub(super) fn turn(&self, wait: Duration) -> Result<orbit_host::FileLock, String> {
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
            held = render(held, self.facts(mode), None);
            self.hold(&held)?;
        }
        if let Some(waiting) = self.candidates()?.waiting {
            tracing::warn!("a firewall change was cut off before the Hub confirmed it");
            self.put_back(&held, waiting.mode)?;
            self.record(|candidates| {
                candidates.waiting = None;
                candidates.reverted.extend(waiting.facts);
            })?;
        }
        Ok(held)
    }

    /// Loads the confirmed table, and saves it.
    pub(super) fn hold(&self, stored: &Stored) -> Result<Loaded, String> {
        let loaded = self.load_table(stored, None)?;
        self.keep(stored)?;
        Ok(loaded)
    }

    /// Makes `stored` the kernel's table and, on a shared host, its Cluster LAN rules Orbit's own in `ufw`, which has
    /// until `until` for it. Answers whether anything changed, and what `ufw` had to say.
    pub(super) fn load_table(
        &self,
        stored: &Stored,
        until: Option<Instant>,
    ) -> Result<Loaded, String> {
        let mut changed = self
            .confirmed_firewall(stored)
            .sync()
            .map_err(|error| error.to_string())?;
        let mut diagnostics = Vec::new();
        if stored.mode == Some(PolicyMode::Coexist) {
            let ufw = (self.sync_ufw_cluster_lan)(&self.roles.prefix, &stored.cluster_lan, until)?;
            for diagnostic in &ufw.diagnostics {
                tracing::warn!("{diagnostic}");
            }
            changed |= ufw.changed;
            diagnostics = ufw.diagnostics;
        }
        Ok((changed, diagnostics))
    }

    /// Brings the `confirmed` table and files back after a candidate of `mode`: the kernel's table first, since `ufw` can
    /// take its time.
    fn put_back(&self, confirmed: &Stored, mode: PolicyMode) -> Result<(), String> {
        self.load_table(confirmed, None)?;
        if mode == PolicyMode::Coexist && confirmed.mode != Some(PolicyMode::Coexist) {
            (self.sync_ufw_cluster_lan)(&self.roles.prefix, &confirmed.cluster_lan, None)?;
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

    /// Changes the node's firewall as `sent`, `mode` and `part` of the node's facts say.
    pub(super) fn change(
        &self,
        sent: &Sent,
        mode: Option<PolicyMode>,
        part: Part,
    ) -> Result<Loaded, String> {
        let confirmed = self.settled(mode)?;
        let next = self
            .content(&confirmed, sent)
            .map_err(|error| error.to_string())?;
        let Some(held) = &confirmed.rendered else {
            if *sent != Sent::Nothing {
                return Err("firewall.mode_unknown: cannot apply new transport ports".into());
            }
            return Ok((self.wait_for_mode(&next)?, Vec::new()));
        };
        let node = self.facts(mode.unwrap_or(held.facts.mode()));
        let facts = part.of(&node, &held.facts);
        // Docker can keep its LAN listeners across a firewall mode change.
        if facts.mode() == PolicyMode::Coexist
            && confirmed.mode != Some(PolicyMode::Coexist)
            && !self.lan_databases()?.is_empty()
        {
            return Err("firewall.lan_databases_active: remove managed database LAN binds before switching to coexistence".into());
        }
        // Newer content names the transport ports itself.
        let moved = held.moved.filter(|_| !newer(&next, &confirmed));
        let tried = if facts.identity() == held.facts.identity() {
            None
        } else if self
            .candidates()?
            .reverted
            .contains(&part.of(&held.facts, &node).identity())
        {
            // The rest of the node was put back before, and stays so beside this part.
            Some(node.identity())
        } else {
            Some(facts.identity())
        };
        let loaded = self.transact(&confirmed, &render(next, facts, moved), tried)?;
        self.settle_facts(part, &held.facts, &node)?;
        Ok(loaded)
    }

    /// After `part` of the node's facts was confirmed in place of the one in `former`: facts that were put back stay so
    /// beside it.
    fn settle_facts(&self, part: Part, former: &Facts, node: &Facts) -> Result<(), String> {
        self.record(|candidates| {
            if part == Part::Whole {
                candidates.reverted.clear();
            } else if candidates
                .reverted
                .contains(&part.of(former, node).identity())
            {
                candidates.reverted.insert(node.identity());
            }
        })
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
    /// table comes from. A table equal to the confirmed one needs no confirmation. `facts` names the node's facts when
    /// the table follows a change of them.
    pub(super) fn transact(
        &self,
        confirmed: &Stored,
        next: &Stored,
        facts: Option<String>,
    ) -> Result<Loaded, String> {
        if next.table() == confirmed.table() {
            return self
                .hold(next)
                .map_err(|error| self.failed(confirmed, next, error).0);
        }
        let Some(applied) = next.applied() else {
            return Err(unconfirmed(
                "the Hub confirms a snapshot, and this node has yet to receive one",
            ));
        };
        self.record(|candidates| {
            candidates.waiting = Some(Waiting {
                mode: next.mode.unwrap_or_default(),
                facts: facts.clone(),
            });
        })?;
        let until = Instant::now() + orbit_proto::firewall::confirm::LIMIT;
        let loaded = self.load_table(next, Some(until)).map_err(|error| {
            if Instant::now() < until {
                return error;
            }
            unconfirmed(error)
        });
        let kept = loaded.and_then(|loaded| {
            (self.confirm)(applied, until).map_err(unconfirmed)?;
            self.keep(next)?;
            Ok(loaded)
        });
        let (kept, settled) = match kept {
            Ok(loaded) => (Ok(loaded), true),
            Err(error) => {
                let (error, restored) = self.failed(confirmed, next, error);
                (Err(error), restored)
            }
        };
        // What could not be put back stays on record, and the next change or repair settles it.
        let recorded = self.record(|candidates| {
            if settled {
                candidates.waiting = None;
            }
            if kept.is_err() {
                candidates.reverted.extend(facts);
            }
        });
        if let Err(error) = recorded {
            tracing::warn!(%error, "cannot record how the firewall change ended");
        }
        kept
    }

    /// Puts `confirmed` back after `next` failed with `error`. Answers the whole error, and whether that worked.
    fn failed(&self, confirmed: &Stored, next: &Stored, error: String) -> (String, bool) {
        match self.put_back(confirmed, next.mode.unwrap_or_default()) {
            Ok(()) => (error, true),
            Err(restore) => (format!("{error}; restore: {restore}"), false),
        }
    }

    /// Marks the start of an order that changes the node's roles, under the role lock.
    pub(super) fn begin_order(&self) -> Result<(), String> {
        let _turn = self.turn(confirm::TURN)?;
        let held = self.settled(None)?;
        let before = self.facts(held.mode.unwrap_or_default()).identity();
        self.record(|candidates| candidates.ordering = Some(before))
    }

    /// Ends it, still under that lock. What a failed one changed about the node is put back as far as the firewall goes,
    /// wherever it failed: only an order about the node brings it in.
    pub(super) fn end_order(&self, failed: bool) -> Result<(), String> {
        let _turn = self.turn(confirm::TURN)?;
        self.settle_order(&self.settled(None)?, failed)
    }

    fn settle_order(&self, held: &Stored, failed: bool) -> Result<(), String> {
        let node = self.facts(held.mode.unwrap_or_default()).identity();
        let confirmed = held.rendered.as_ref().map(|held| held.facts.identity());
        self.record(|candidates| {
            let before = candidates.ordering.take();
            if failed
                && before.is_some_and(|before| before != node)
                && confirmed != Some(node.clone())
            {
                candidates.reverted.insert(node);
            }
        })
    }

    /// The agent's own upkeep: loads the confirmed table when the kernel holds another, and tries what the node's facts
    /// ask for once.
    pub(super) fn upkeep(&self, mode: Option<PolicyMode>) -> Result<(), String> {
        let confirmed = self.settled(mode)?;
        let Some(held) = &confirmed.rendered else {
            return self.wait_for_mode(&confirmed).map(drop);
        };
        // While a role order runs the facts are half changed, and it brings them in itself.
        let settled = role::try_lock(self.roles)?;
        if settled.is_some() {
            self.settle_order(&confirmed, true)?;
        }
        let node = self.facts(mode.unwrap_or(held.facts.mode()));
        let reverted = self.candidates()?.reverted.contains(&node.identity());
        // Before its first snapshot the node has nothing the Hub could confirm.
        if settled.is_none() || reverted || confirmed.revision == 0 {
            return self.load_table(&confirmed, None).map(drop);
        }
        self.change(&Sent::Nothing, mode, Part::Whole).map(drop)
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
            let Some(held) = &confirmed.rendered else {
                return self.wait_for_mode(&confirmed).map(drop);
            };
            let node = self.facts(held.facts.mode());
            let next = with_transport(&confirmed, held, &content, &node);
            let former = held.facts.clone();
            // Recorded first, so that a step that fails halfway puts back what it loaded.
            let (_, _, next, ..) = moved.insert((turn, confirmed, next, former, node));
            self.load_table(next, None).map(drop)
        });
        let Some((_turn, confirmed, next, former, node)) = moved else {
            return done;
        };
        done.and_then(|done| {
            self.keep(&next)?;
            self.settle_facts(Part::Tunnel, &former, &node)?;
            Ok(done)
        })
        .map_err(|error| self.failed(&confirmed, &next, error).0)
    }
}

/// Whether an order brought `content` in place of the `confirmed` one.
fn newer(content: &Stored, confirmed: &Stored) -> bool {
    content.revision != confirmed.revision || content.transport_ports != confirmed.transport_ports
}

/// The `confirmed` policy with the `WireGuard` interface and listeners, and so the forwarding between its peers, that
/// `content` and the `node` give. The port that `content` names stays on record beside the snapshot the node still holds.
fn with_transport(confirmed: &Stored, held: &Rendered, content: &Stored, node: &Facts) -> Stored {
    let facts = Part::Tunnel.of(node, &held.facts);
    let moved = if newer(content, confirmed) {
        content.transport_ports.map(|ports| Moved {
            wireguard: ports.wireguard,
        })
    } else {
        held.moved
    };
    let transport = facts.policy(confirmed.transport_ports, moved);
    Stored {
        rendered: Some(Rendered {
            policy: HostPolicy {
                wireguard_interface: transport.wireguard_interface,
                wireguard_ports: transport.wireguard_ports,
                ..held.policy.clone()
            },
            protected_wireguard_ports: transport.protected_wireguard_ports,
            digest: held.digest,
            facts,
            moved,
        }),
        ..confirmed.clone()
    }
}
