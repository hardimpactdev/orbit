//! One change of the firewall at a time, kept only once the Hub confirmed it.
//!
//! The confirmed table is saved as it was rendered ([`super::Rendered`]), because role marks and SSH ports change on the
//! node before the firewall follows: built from them again, a rejected table would come back. Boot and repair load it
//! with the Hub down.
//!
//! A table that differs is a candidate. It is recorded before the kernel changes ([`Candidates`]), loaded, and saved
//! once the node reached the Hub over a new connection ([`super::confirm`]). Without that the confirmed table comes back,
//! by the same process or by the next one that starts. The time for all of it starts before the kernel changes, so work
//! on `ufw` leaves less of it for the Hub.
//!
//! On a shared host the change only adds to `ufw` until the Hub answered: Orbit's confirmed rules stay there beside the
//! new ones, so going back never waits for a slow `ufw` to bring one of them back. What it added is on a ledger
//! ([`ClusterLanChange`]). No command starts, and no answer is waited for, unless all of that can still be taken back in
//! time at the pace `ufw` showed for it. The kernel's table never waits for a `ufw` that does not end.
//!
//! With the answer the new policy is the confirmed one and is saved. Only then do the rules it takes away leave `ufw`.
//! Until they have, the node reports the former snapshot as the applied one ([`Cleaning`]): an address that lost its
//! access must not keep it under the new one. The order that brought the snapshot fails, and the next repair goes on.
//!
//! Two kinds of change need no confirmation: temporary grants and database listeners, which are kept in files of their
//! own, and what a step that moves the node's own transport needs ([`HostFirewall::moving`]), since the path to the Hub
//! may not exist then.
//!
//! Each order changes its own part ([`Part`]). Facts of the node that were put back stay on record, each for itself, so no
//! other order, no other change of the node and no repair brings them in by the way.
//!
//! Every writer takes its turn through one lock file, the console's emergency commands included. Reading takes no lock.

use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use orbit_firewall::ufw_shim::ClusterLanChange;

use super::facts::{Moved, Part};
use super::*;

/// What was tried since the node's facts were last confirmed, in `firewall/candidates.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Candidates {
    /// The table that is loaded, recorded before the kernel changed.
    waiting: Option<Waiting>,
    /// The confirmed policy takes rules away that `ufw` may still hold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cleaning: Option<Cleaning>,
    /// The confirmed facts, with those of the node in their place that were put back. Without any there are none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reverted: Option<Facts>,
    /// The node before an order that changes its roles step by step. One that was cut off leaves this behind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ordering: Option<Facts>,
    /// The confirmed policy is being saved, in more than one file. `rules.json` comes last and alone counts until then.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) keeping: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Waiting {
    /// Its mode: a candidate for a shared host also changes Orbit's own `ufw` rules.
    mode: PolicyMode,
    /// Its identity: a crash after it was saved leaves the confirmed table on record as one that waits.
    table: Option<String>,
    /// What counts as put back once it is.
    tried: Facts,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Cleaning {
    /// The last snapshot whose rules `ufw` held alone.
    former: Option<Applied>,
}

impl Candidates {
    /// What of the `node` was put back and is still so, in place of the `confirmed` facts.
    fn put_back(&self, node: &Facts, confirmed: &Facts) -> Facts {
        match &self.reverted {
            Some(reverted) => node.still(reverted, confirmed),
            None => confirmed.clone(),
        }
    }
}

/// How long after its time everything of a candidate is taken back. The kernel's table goes first and at once. The change
/// keeps enough of the whole time for `ufw`.
const GIVE_BACK: Duration = Duration::from_secs(8);

/// How much longer `ufw` gets when it is slower on the way back than it was before. What it has not taken back by then is
/// on record for the next repair.
const OVERRUN: Duration = Duration::from_secs(1);

/// How long a killed `ufw` has to end before the change goes on without it.
const KILLED: Duration = Duration::from_millis(500);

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

/// A change that is confirmed and saved.
#[derive(Debug, Default)]
pub(super) struct Changed {
    pub changed: bool,
    /// What `ufw` had to say.
    pub diagnostics: Vec<String>,
    /// Why `ufw` may still hold rules that the change takes away.
    pub unfinished: Option<String>,
}

impl From<Loaded> for Changed {
    fn from((changed, diagnostics): Loaded) -> Self {
        Self {
            changed,
            diagnostics,
            unfinished: None,
        }
    }
}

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
        if candidates.waiting.is_some() || candidates.cleaning.is_some() {
            return Some(Unconfirmed::Waiting);
        }
        let node = self.facts(mode);
        let Some(confirmed) = &held.rendered else {
            return Some(Unconfirmed::Untried);
        };
        let table = |facts| render(held.clone(), facts, confirmed.moved).table();
        let reverted = candidates.put_back(&node, &confirmed.facts);
        let new = Part::New.of(&node, &confirmed.facts, &reverted);
        if table(node) == held.table() {
            None
        } else if table(new) == held.table() {
            Some(Unconfirmed::Reverted)
        } else {
            Some(Unconfirmed::Untried)
        }
    }

    /// The snapshot the node says it applied: that of the confirmed policy once `ufw` holds no rule it takes away.
    pub(super) fn applied(&self, held: &Stored) -> Result<Option<Applied>, String> {
        Ok(match self.candidates()?.cleaning {
            Some(cleaning) => cleaning.former,
            None => held.applied(),
        })
    }

    /// Whether a fact that was put back changed since, so that it has to be forgotten.
    pub(super) fn outdated(&self, mode: Option<PolicyMode>) -> Result<bool, String> {
        let candidates = self.candidates()?;
        let held = self.held()?;
        let (Some(reverted), Some(confirmed)) = (&candidates.reverted, &held.rendered) else {
            return Ok(false);
        };
        let node = self.facts(mode.unwrap_or(confirmed.facts.mode()));
        Ok(candidates.ordering.is_none()
            && candidates.put_back(&node, &confirmed.facts) != *reverted)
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
            if waiting.table != held.table() {
                tracing::warn!("a firewall change was cut off before the Hub confirmed it");
                self.put_back(&held, waiting.mode)?;
            }
            self.record(|candidates| {
                candidates.waiting = None;
                candidates.reverted = Some(waiting.tried);
            })?;
        }
        Ok(held)
    }

    /// Loads the confirmed table, and saves it.
    pub(super) fn hold(&self, stored: &Stored) -> Result<Loaded, String> {
        let loaded = self.load_confirmed(stored)?;
        self.keep(stored)?;
        Ok(loaded)
    }

    /// Makes the confirmed policy `stored` the kernel's table and, on a shared host, its Cluster LAN rules the only ones
    /// of Orbit's in `ufw`.
    pub(super) fn load_confirmed(&self, stored: &Stored) -> Result<Loaded, String> {
        let loaded = self.load_table(stored, ClusterLanStep::Replace, None, &Arc::default())?;
        self.record(|candidates| candidates.cleaning = None)?;
        Ok((loaded.changed, loaded.diagnostics))
    }

    /// Makes `stored` the kernel's table and, on a shared host, takes the `step` with its Cluster LAN rules in `ufw`,
    /// which has until `until` for it.
    fn load_table(
        &self,
        stored: &Stored,
        step: ClusterLanStep,
        until: Option<Instant>,
        change: &Arc<Mutex<ClusterLanChange>>,
    ) -> Result<ClusterLanSync, String> {
        let changed = self.load_kernel(stored)?;
        if stored.mode != Some(PolicyMode::Coexist) {
            return Ok(ClusterLanSync {
                changed,
                ..ClusterLanSync::default()
            });
        }
        let mut loaded = self.ufw(&stored.cluster_lan, step, until, change)?;
        for diagnostic in &loaded.diagnostics {
            tracing::warn!("{diagnostic}");
        }
        loaded.changed |= changed;
        Ok(loaded)
    }

    fn load_kernel(&self, stored: &Stored) -> Result<bool, String> {
        self.confirmed_firewall(stored)
            .sync()
            .map_err(|error| error.to_string())
    }

    /// Takes a `step` in `ufw`, on a thread of its own when it has to end by `until`: a killed program can be stuck in the
    /// kernel, and the table must not stay with it. That thread starts no further command.
    fn ufw(
        &self,
        allows: &[ClusterLanAllow],
        step: ClusterLanStep,
        until: Option<Instant>,
        change: &Arc<Mutex<ClusterLanChange>>,
    ) -> Result<ClusterLanSync, String> {
        let sync = self.sync_ufw_cluster_lan;
        let Some(until) = until else {
            return sync(&self.roles.prefix, allows, step, None, change);
        };
        let (prefix, allows) = (self.roles.prefix.clone(), allows.to_vec());
        let change = Arc::clone(change);
        let (answer, answers) = mpsc::channel();
        std::thread::Builder::new()
            .name("firewall-ufw".into())
            .spawn(move || answer.send(sync(&prefix, &allows, step, Some(until), &change)))
            .map_err(|error| format!("cannot start a thread for ufw: {error}"))?;
        answers
            .recv_timeout(until.saturating_duration_since(Instant::now()) + KILLED)
            .map_err(|_| "ufw did not end in time")?
    }

    /// Brings the `confirmed` table and files back after a candidate of `mode` of which nothing else is known: the
    /// kernel's table first, since `ufw` can take its time.
    fn put_back(&self, confirmed: &Stored, mode: PolicyMode) -> Result<(), String> {
        self.load_confirmed(confirmed)?;
        if mode == PolicyMode::Coexist && confirmed.mode != Some(PolicyMode::Coexist) {
            let allows = &confirmed.cluster_lan;
            self.ufw(allows, ClusterLanStep::Replace, None, &Arc::default())?;
        }
        self.keep(confirmed)
    }

    /// The same after a `change` of this process, whose ledger names what `ufw` has to do for it by `until`.
    fn take_back(
        &self,
        confirmed: &Stored,
        change: &Arc<Mutex<ClusterLanChange>>,
        until: Instant,
    ) -> Result<(), String> {
        self.load_kernel(confirmed)?;
        self.ufw(&[], ClusterLanStep::Undo, Some(until), change)?;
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
        part: Part<'_>,
    ) -> Result<Changed, String> {
        let confirmed = self.settled(mode)?;
        let next = self
            .content(&confirmed, sent)
            .map_err(|error| error.to_string())?;
        let Some(held) = &confirmed.rendered else {
            if *sent != Sent::Nothing {
                return Err("firewall.mode_unknown: cannot apply new transport ports".into());
            }
            return Ok((self.wait_for_mode(&next)?, Vec::new()).into());
        };
        let node = self.facts(mode.unwrap_or(held.facts.mode()));
        let reverted = self.candidates()?.put_back(&node, &held.facts);
        let facts = part.of(&node, &held.facts, &reverted);
        // Docker can keep its LAN listeners across a firewall mode change.
        if facts.mode() == PolicyMode::Coexist
            && confirmed.mode != Some(PolicyMode::Coexist)
            && !self.lan_databases()?.is_empty()
        {
            return Err("firewall.lan_databases_active: remove managed database LAN binds before switching to coexistence".into());
        }
        // Newer content names the transport ports itself.
        let moved = held.moved.filter(|_| !newer(&next, &confirmed));
        let tried = part.tried(&node, &reverted);
        self.transact(&confirmed, &render(next, facts, moved), tried)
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

    /// Loads the table of `next` and keeps it once the Hub confirmed it. Before that it is kept whole or not at all: when
    /// a part fails, the table and the files of `confirmed` come back. A table equal to the confirmed one needs no
    /// confirmation. `tried` is what counts as put back afterwards.
    pub(super) fn transact(
        &self,
        confirmed: &Stored,
        next: &Stored,
        tried: Facts,
    ) -> Result<Changed, String> {
        if next.table() == confirmed.table() {
            let loaded = self
                .hold(next)
                .map_err(|error| self.failed(confirmed, next, error))?;
            self.record(|candidates| candidates.reverted = Some(tried))?;
            return Ok(loaded.into());
        }
        let Some(applied) = next.applied() else {
            return Err(unconfirmed(
                "the Hub confirms a snapshot, and this node has yet to receive one",
            ));
        };
        self.record(|candidates| {
            candidates.waiting = Some(Waiting {
                mode: next.mode.unwrap_or_default(),
                table: next.table(),
                tried: tried.clone(),
            });
        })?;
        let until = Instant::now() + self.limit;
        let in_time = |done: Result<ClusterLanSync, String>| {
            if Instant::now() < until {
                return done;
            }
            Err(unconfirmed(
                done.err().unwrap_or_else(|| "the time is up".into()),
            ))
        };
        let back = until + GIVE_BACK;
        let cleaning = self.candidates()?.cleaning;
        let held = match confirmed.mode {
            Some(PolicyMode::Coexist) => confirmed.cluster_lan.clone(),
            _ => Vec::new(),
        };
        let change = Arc::new(Mutex::new(ClusterLanChange::new(held, back)));
        let loaded = in_time(self.load_table(next, ClusterLanStep::Add, Some(until), &change));
        let kept = loaded.and_then(|loaded| {
            // The Hub gets no time that `ufw` needs to take back what it added.
            let undo_by = change
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .undo_by();
            let answer_by = undo_by.map_or(until, |by| until.min(by));
            (self.confirm)(applied, answer_by).map_err(unconfirmed)?;
            if Instant::now() >= answer_by {
                return Err(unconfirmed("the Hub's answer came too late"));
            }
            let former = self.applied(confirmed)?;
            if !loaded.stale.is_empty() {
                self.record(|candidates| candidates.cleaning = Some(Cleaning { former }))?;
            }
            self.keep(next)?;
            Ok(loaded)
        });
        let (kept, settled) = match kept {
            Ok(loaded) => (Ok(self.clean(loaded, back, &change)), true),
            Err(error) => match self.take_back(confirmed, &change, back + OVERRUN) {
                Ok(()) => (Err(error), true),
                Err(restore) => (Err(format!("{error}; restore: {restore}")), false),
            },
        };
        // What could not be put back stays on record, and the next change or repair settles it.
        let recorded = self.record(|candidates| {
            if settled {
                candidates.waiting = None;
            }
            match &kept {
                Ok(changed) if changed.unfinished.is_none() => candidates.cleaning = None,
                Ok(_) => {}
                Err(_) => candidates.cleaning = cleaning,
            }
            candidates.reverted = Some(tried);
        });
        if let Err(error) = recorded {
            tracing::warn!(%error, "cannot record how the firewall change ended");
        }
        kept
    }

    /// Deletes the rules from `ufw` that the change, now saved, takes away.
    fn clean(
        &self,
        loaded: ClusterLanSync,
        until: Instant,
        change: &Arc<Mutex<ClusterLanChange>>,
    ) -> Changed {
        let mut changed = Changed {
            changed: loaded.changed || !loaded.stale.is_empty(),
            diagnostics: loaded.diagnostics,
            unfinished: None,
        };
        if !loaded.stale.is_empty()
            && let Err(error) = self.ufw(&loaded.stale, ClusterLanStep::Delete, Some(until), change)
        {
            tracing::warn!(%error, "ufw still admits addresses that the confirmed firewall takes away");
            changed.unfinished = Some(error);
        }
        changed
    }

    /// Puts `confirmed` back after `next` failed with `error`, and answers the whole error.
    fn failed(&self, confirmed: &Stored, next: &Stored, error: String) -> String {
        match self.put_back(confirmed, next.mode.unwrap_or_default()) {
            Ok(()) => error,
            Err(restore) => format!("{error}; restore: {restore}"),
        }
    }

    /// Marks the start of an order that changes the node's roles, under the role lock. One that was cut off runs again
    /// when the Hub sends it again: what counts is the node before its first start.
    pub(super) fn begin_order(&self) -> Result<(), String> {
        let _turn = self.turn(confirm::TURN)?;
        let held = self.settled(None)?;
        let before = self.facts(held.mode.unwrap_or_default());
        self.record(|candidates| {
            candidates.ordering.get_or_insert(before);
        })
    }

    /// Ends it, still under that lock. What a failed one changed about the node is put back as far as the firewall goes,
    /// wherever it failed: only an order about the node brings it in.
    pub(super) fn end_order(&self, failed: bool) -> Result<(), String> {
        let _turn = self.turn(confirm::TURN)?;
        self.settle_order(&self.settled(None)?, failed)
    }

    fn settle_order(&self, held: &Stored, failed: bool) -> Result<(), String> {
        let node = self.facts(held.mode.unwrap_or_default());
        self.record(|candidates| {
            let Some(before) = candidates.ordering.take() else {
                return;
            };
            if let (true, Some(confirmed)) = (failed, &held.rendered) {
                let reverted = candidates.put_back(&node, &confirmed.facts);
                candidates.reverted = Some(node.changed_from(&before, &reverted));
            }
        })
    }

    /// The agent's own upkeep: loads the confirmed table when the kernel holds another, and tries what the node's facts
    /// ask for once.
    pub(super) fn upkeep(&self, mode: Option<PolicyMode>) -> Result<(), String> {
        let confirmed = self.settled(mode)?;
        if confirmed.rendered.is_none() {
            return self.wait_for_mode(&confirmed).map(drop);
        }
        // While a role order runs the facts are half changed, and it brings them in itself.
        let settled = role::try_lock(self.roles)?;
        if settled.is_some() {
            self.settle_order(&confirmed, true)?;
        }
        // Before its first snapshot the node has nothing the Hub could confirm.
        if settled.is_none() || confirmed.revision == 0 {
            return self.load_confirmed(&confirmed).map(drop);
        }
        self.change(&Sent::Nothing, mode, Part::New).map(drop)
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
            let reverted = self.candidates()?.put_back(&node, &held.facts);
            let tried = Part::Tunnel.tried(&node, &reverted);
            // Recorded first, so that a step that fails halfway puts back what it loaded.
            let (_, _, next, _) = moved.insert((turn, confirmed, next, tried));
            self.load_confirmed(next).map(drop)
        });
        let Some((_turn, confirmed, next, tried)) = moved else {
            return done;
        };
        done.and_then(|done| {
            self.keep(&next)?;
            self.record(|candidates| candidates.reverted = Some(tried))?;
            Ok(done)
        })
        .map_err(|error| self.failed(&confirmed, &next, error))
    }
}

/// Whether an order brought `content` in place of the `confirmed` one.
fn newer(content: &Stored, confirmed: &Stored) -> bool {
    content.revision != confirmed.revision || content.transport_ports != confirmed.transport_ports
}

/// The `confirmed` policy with the `WireGuard` interface and listeners, and so the forwarding between its peers, that
/// `content` and the `node` give. The port that `content` names stays on record beside the snapshot the node still holds.
fn with_transport(confirmed: &Stored, held: &Rendered, content: &Stored, node: &Facts) -> Stored {
    let facts = Part::Tunnel.of(node, &held.facts, &held.facts);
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
