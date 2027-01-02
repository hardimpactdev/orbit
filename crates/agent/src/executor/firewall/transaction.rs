//! One change of the firewall at a time, kept only once the Hub confirmed it.
//!
//! The confirmed table is saved as it was rendered ([`super::Rendered`]), because role marks and SSH ports change on the
//! node before the firewall follows: built from them again, a rejected table would come back. Boot and repair load it
//! with the Hub down.
//!
//! A table that differs is a candidate. It is recorded before the kernel changes ([`Candidates`]), loaded, and saved
//! once the node reached the Hub over a new connection ([`super::confirm`]). Without that the confirmed table comes back,
//! by the same process or by the next one that starts.
//!
//! On a shared host `ufw` is not touched before that answer: the path to the Hub needs none of Orbit's rules there, so
//! however slow `ufw` is, neither the trial nor the way back waits for it. With the answer the new Cluster LAN rules are
//! added beside the former ones. When that fails or takes too long, the confirmed table comes back as well. Then the
//! policy is saved, and the rules it takes away leave `ufw`. Until all of them have, the node reports the former snapshot
//! as the applied one ([`Cleaning`]), and each start, repair and later change goes on with it: an address that lost its
//! access must not keep it under the new one. Nothing else waits for that.
//!
//! Once a change is saved, the connections it takes the access from end ([`super::revoke`]).
//!
//! Two kinds of change need no confirmation: temporary grants and database listeners, which are kept in files of their
//! own, and what a step that moves the node's own transport needs ([`HostFirewall::moving`]), since the path to the Hub
//! may not exist then.
//!
//! Each order changes its own part ([`Part`]). Facts of the node that were put back stay on record, each for itself, so no
//! other order, no other change of the node and no repair brings them in by the way.
//!
//! Every writer takes its turn through one lock file, the console's emergency commands included. Reading waits for no turn.
//!
//! An order that switches the node's access keeps what became of it beside the candidate
//! ([`orbit_proto::firewall::switch::Progress`]), until the next switch. It is written before anything else of the order, so
//! an order that left nothing there changed nothing.
//!
//! The order that retires `ufw` ([`super::retire`]) marks its attempt there too. While it is marked, the policy from before is
//! the confirmed one for every reader, and the next turn undoes the attempt before anything else.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use super::facts::{Moved, Part};
use super::retire::Attempt;
use super::revoke::loaded;
use orbit_firewall::store::Live;
use orbit_proto::firewall::switch::{Failure, NOT_STARTED, Phase, Progress, Retirement};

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
    /// The last switch of the node's access that an order began.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) switch: Option<Progress>,
    /// The attempt to retire `ufw` that has neither been kept nor undone. Taking it away is what ends it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) attempt: Option<Box<Attempt>>,
    /// The last retirement of `ufw` that an order began.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) retirement: Option<Retirement>,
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
    /// Whether a table waits for its end, or `ufw` for that of the former one or for its own.
    pub(super) const fn is_pending(&self) -> bool {
        self.waiting.is_some() || self.cleaning.is_some() || self.attempt.is_some()
    }

    /// Whether a change of the node's roles is half way.
    pub(super) const fn is_ordering(&self) -> bool {
        self.ordering.is_some()
    }

    /// Says that what the node tries now is confirmed, with the `facts` it was rendered on.
    pub(super) fn confirm_facts(&mut self, facts: Facts) {
        self.reverted = Some(facts);
    }

    /// Settles the switch that began by what the node `held` in the end: its snapshot, or another one because it `failed`. A
    /// candidate that could not be put back yet leaves it open.
    fn end_switch(&mut self, held: Option<Applied>, failed: Option<Failure>) {
        let Some(switch) = self.switch.as_mut() else {
            return;
        };
        if switch.phase != Phase::Pending {
            return;
        }
        let kept = held == Some(switch.candidate);
        // What failed first is the reason, not that a later start had to put the table back.
        if !kept {
            switch.failure = switch.failure.take().or(failed);
        }
        if self.waiting.is_none() {
            switch.phase = if kept {
                Phase::Confirmed
            } else {
                Phase::Reverted
            };
        }
    }

    /// What of the `node` was put back and is still so, in place of the `confirmed` facts.
    fn put_back(&self, node: &Facts, confirmed: &Facts) -> Facts {
        match &self.reverted {
            Some(reverted) => node.still(reverted, confirmed),
            None => confirmed.clone(),
        }
    }
}

/// How long `ufw` has once the Hub answered, counted from the end of the time for that answer. A confirmed table whose
/// rules `ufw` does not take by then goes back, still within 30 seconds of its load. The way back in `ufw` gets as long.
/// What is left to delete then has no such limit: a repair goes on with it.
pub(super) const SETTLE: Duration = Duration::from_secs(8);

/// How long a killed `ufw` has to end before the change goes on without it.
const KILLED: Duration = Duration::from_millis(500);

/// The error of a table that was not kept.
pub(super) fn unconfirmed(why: impl std::fmt::Display) -> String {
    format!("firewall.unconfirmed: the last confirmed firewall stays loaded: {why}")
}

/// The failure that `error` says, without any secret in it.
pub(super) fn failure_of(error: &ActionError) -> Failure {
    Failure {
        code: error.code().to_owned(),
        reason: redacted(error.message()),
    }
}

/// `error` without any secret: what the Hub's address or a program says of a failure can hold one.
pub(super) fn redacted(error: &str) -> String {
    orbit_redact::redact_credentials(error)
}

/// The refusal of a switch before it began.
fn not_started(error: ActionError) -> ActionError {
    error
        .map_message(|text| redacted(&text))
        .with_details(json!({ NOT_STARTED: true }))
}

/// `content` rendered on `facts`.
pub(super) fn render(mut content: Stored, facts: Facts, moved: Option<Moved>) -> Stored {
    let mut policy = content.policy(&facts, moved);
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

/// The turn of an order, with what the node held at its start.
pub(super) struct Turn {
    pub mode: PolicyMode,
    pub confirmed: Stored,
    _lock: orbit_host::FileLock,
}

/// A change that is confirmed and saved.
#[derive(Debug, Default)]
pub(super) struct Changed {
    pub changed: bool,
    /// What `ufw` had to say.
    pub diagnostics: Vec<String>,
    /// Why `ufw` may still hold rules that the change takes away.
    pub unfinished: Option<String>,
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
        if candidates.is_pending() {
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

    /// Whether the node still says something that was put back, so that its facts are not those of the `held` policy.
    pub(super) fn has_put_back(&self, candidates: &Candidates, held: &Stored) -> bool {
        held.rendered.as_ref().is_some_and(|rendered| {
            let node = self.facts(rendered.facts.mode());
            candidates.put_back(&node, &rendered.facts) != rendered.facts
        })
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

impl<N: Kernel + Copy> HostFirewall<'_, N> {
    /// What the node confirmed last. A candidate that a crash or a restart cut off is put back first. A node without a
    /// confirmed policy takes the one its facts give once its mode is known: there is nothing to go back to yet.
    pub(super) fn settled(&self, probed: Option<PolicyMode>) -> Result<Stored, String> {
        self.settle_retirement()?;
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
                self.put_back(&held, waiting.mode, None)?;
            }
            self.record(|candidates| {
                candidates.waiting = None;
                candidates.reverted = Some(waiting.tried);
            })?;
        }
        // Whoever began it had its turn before this one, and is gone.
        self.record(|candidates| {
            candidates.end_switch(
                held.applied(),
                Some(Failure {
                    code: "firewall.unconfirmed".into(),
                    reason: unconfirmed("the switch was cut off before the Hub confirmed it"),
                }),
            );
        })?;
        Ok(held)
    }

    /// Runs the order of a switch, which has its turn and found the node as `confirmed`, and keeps what became of it.
    pub(super) fn switch(
        &self,
        order: &str,
        snapshot: &Snapshot,
        run: impl FnOnce() -> Result<Value, ActionError>,
    ) -> Result<Value, ActionError> {
        self.record(|candidates| {
            candidates.switch = Some(Progress {
                order: order.to_owned(),
                candidate: snapshot.applied(),
                access: snapshot.access.unwrap_or_default(),
                phase: Phase::Pending,
                failure: None,
            });
        })
        .map_err(store_failure)
        .map_err(not_started)?;
        let ended = run().map_err(|error| error.map_message(|text| redacted(&text)));
        let failed = ended.as_ref().err().map(failure_of);
        let recorded = self.held().and_then(|held| {
            self.record(|candidates| candidates.end_switch(held.applied(), failed))
        });
        // The next turn finds the switch still open, and settles it by the same record.
        if let Err(error) = recorded {
            tracing::warn!(%error, "cannot record how the switch of the firewall's access ended");
        }
        ended
    }

    /// The turn of a change that may be the switch `order`. One that gets none did not begin.
    pub(super) fn turn_of(&self, order: Option<&str>) -> Result<Turn, ActionError> {
        let turn = self
            .turn(confirm::TURN)
            .and_then(|turn| Ok((turn, self.configured()?)));
        let (lock, (mode, confirmed)) = turn.map_err(store_failure).map_err(|error| {
            if order.is_some() {
                not_started(error)
            } else {
                error
            }
        })?;
        Ok(Turn {
            mode,
            confirmed,
            _lock: lock,
        })
    }

    /// Loads the confirmed table, and saves it.
    pub(super) fn hold(&self, stored: &Stored) -> Result<Changed, String> {
        let loaded = self.load_confirmed(stored)?;
        self.keep(stored)?;
        Ok(loaded)
    }

    /// Makes the confirmed policy `stored` the kernel's table and, on a shared host, its Cluster LAN rules the only ones
    /// of Orbit's in `ufw`. Only those that are to be deleted can be left: the answer says so, and the node reports it.
    pub(super) fn load_confirmed(&self, stored: &Stored) -> Result<Changed, String> {
        self.load_exactly(stored, stored, false, None)
    }

    /// [`Self::load_confirmed`], also when `ufw` holds rules of a candidate that is `shared` while `stored` is not. While a
    /// rule is left, the snapshot of the `former` policy is the applied one.
    fn load_exactly(
        &self,
        stored: &Stored,
        former: &Stored,
        shared: bool,
        until: Option<Instant>,
    ) -> Result<Changed, String> {
        let changed = self.load_kernel(stored)?;
        if !shared && !is_shared(stored) && self.candidates()?.cleaning.is_none() {
            return Ok(Changed {
                changed,
                ..Changed::default()
            });
        }
        let mut added = self.add(stored, until)?;
        added.changed |= changed;
        self.clean(added, former, until)
    }

    /// Adds the Cluster LAN rules of `stored` to `ufw`, and names Orbit's other ones there.
    fn add(&self, stored: &Stored, until: Option<Instant>) -> Result<ClusterLanSync, String> {
        let allows = if is_shared(stored) {
            &stored.cluster_lan[..]
        } else {
            &[]
        };
        let added = self.ufw(allows, ClusterLanStep::Add, until)?;
        for diagnostic in &added.diagnostics {
            tracing::warn!("{diagnostic}");
        }
        Ok(added)
    }

    /// Deletes the rules from `ufw` that the confirmed policy takes away. What `ufw` does not delete by `until` stays on
    /// record, with the snapshot of the `former` policy as the applied one. Without `until`, which only a change has, each
    /// deletion gets all the time `ufw` may take for one: a slow `ufw` ends up with none left.
    fn clean(
        &self,
        added: ClusterLanSync,
        former: &Stored,
        until: Option<Instant>,
    ) -> Result<Changed, String> {
        let mut changed = Changed {
            changed: added.changed || !added.stale.is_empty(),
            diagnostics: added.diagnostics,
            unfinished: None,
        };
        if !added.stale.is_empty()
            && let Err(error) = self.ufw(&added.stale, ClusterLanStep::Delete, until)
        {
            tracing::warn!(%error, "ufw still admits addresses that the confirmed firewall takes away");
            self.start_cleaning(former)?;
            changed.unfinished = Some(error);
            return Ok(changed);
        }
        self.record(|candidates| candidates.cleaning = None)?;
        Ok(changed)
    }

    fn start_cleaning(&self, former: &Stored) -> Result<(), String> {
        self.record(|candidates| {
            candidates.cleaning.get_or_insert(Cleaning {
                former: former.applied(),
            });
        })
    }

    /// Makes the confirmed policy `stored` the kernel's table, and touches nothing else.
    pub(super) fn load_kernel(&self, stored: &Stored) -> Result<bool, String> {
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
    ) -> Result<ClusterLanSync, String> {
        let sync = self.sync_ufw_cluster_lan;
        let Some(until) = until else {
            return sync(&self.roles.prefix, allows, step, None);
        };
        let (prefix, allows) = (self.roles.prefix.clone(), allows.to_vec());
        let (answer, answers) = mpsc::channel();
        std::thread::Builder::new()
            .name("firewall-ufw".into())
            .spawn(move || answer.send(sync(&prefix, &allows, step, Some(until))))
            .map_err(|error| format!("cannot start a thread for ufw: {error}"))?;
        answers
            .recv_timeout(until.saturating_duration_since(Instant::now()) + KILLED)
            .map_err(|_| "ufw did not end in time")?
    }

    /// Brings the `confirmed` table, its rules in `ufw` and the files back after a candidate of `mode`: the kernel's table
    /// first, since `ufw`, which has until `until`, can take its time.
    fn put_back(
        &self,
        confirmed: &Stored,
        mode: PolicyMode,
        until: Option<Instant>,
    ) -> Result<(), String> {
        self.load_exactly(confirmed, confirmed, mode == PolicyMode::Coexist, until)?;
        self.keep(confirmed)
    }

    /// The content `sent` leaves the node with, once it is newer than what the node holds.
    pub(super) fn content(&self, confirmed: &Stored, sent: &Sent) -> Result<Stored, ActionError> {
        let mut next = confirmed.clone();
        match sent {
            Sent::Snapshot(snapshot) if confirmed.is_older_than(snapshot)? => {
                next = confirmed.with(snapshot, self.zones)?;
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
        self.change_from(&confirmed, sent, mode, part)
    }

    /// [`Self::change`] of a node that this turn already found as `confirmed`.
    pub(super) fn change_from(
        &self,
        confirmed: &Stored,
        sent: &Sent,
        mode: Option<PolicyMode>,
        part: Part<'_>,
    ) -> Result<Changed, String> {
        let mut next = self
            .content(confirmed, sent)
            .map_err(|error| error.to_string())?;
        // An operator's converge also follows an address or a default route that moved to another interface.
        if part == Part::All
            && let Some(strict) = &mut next.strict
        {
            strict.zones =
                (self.zones)(strict.lan_address).map_err(|error| unresolved(error).to_string())?;
        }
        let Some(held) = &confirmed.rendered else {
            if *sent != Sent::Nothing {
                return Err("firewall.mode_unknown: cannot apply new transport ports".into());
            }
            return Ok(Changed {
                changed: self.wait_for_mode(&next)?,
                ..Changed::default()
            });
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
        let moved = held.moved.filter(|_| !newer(&next, confirmed));
        let tried = part.tried(&node, &reverted);
        let next = render(next, facts, moved);
        if let Some(rendered) = &next.rendered {
            let checked = rendered.policy.check_strict();
            checked.map_err(|error| error.to_string())?;
        }
        self.transact(confirmed, &next, tried)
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

    /// Has the Hub confirm `applied`, whose table is loaded, by `until`.
    pub(super) fn ask(&self, applied: Applied, until: Instant) -> Result<(), String> {
        (self.confirm)(applied, until).map_err(unconfirmed)?;
        if Instant::now() >= until {
            return Err(unconfirmed("the Hub's answer came too late"));
        }
        Ok(())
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
                .load_exactly(next, confirmed, false, None)
                .and_then(|loaded| self.keep(next).map(|()| loaded))
                .map_err(|error| self.failed(confirmed, next, error))?;
            self.record(|candidates| candidates.reverted = Some(tried))?;
            self.revoke(next);
            return Ok(loaded);
        }
        let Some(applied) = next.applied() else {
            return Err(unconfirmed(
                "the Hub confirms a snapshot, and this node has yet to receive one",
            ));
        };
        let before = self.live(confirmed)?;
        self.record(|candidates| {
            candidates.waiting = Some(Waiting {
                mode: next.mode.unwrap_or_default(),
                table: next.table(),
                tried: tried.clone(),
            });
        })?;
        let until = Instant::now() + self.limit;
        let tried_out = self.load_kernel(next).and_then(|changed| {
            self.ask(applied, until)?;
            Ok(changed)
        });
        // Nothing but the kernel changed so far.
        let ended = match tried_out {
            Ok(changed) => self
                .take_on(confirmed, next, changed, until + self.settle, before)
                .map_err(|error| {
                    let mode = next.mode.unwrap_or_default();
                    let until = Instant::now() + self.settle;
                    (error, self.put_back(confirmed, mode, Some(until)))
                }),
            Err(error) => Err((error, self.load_kernel(confirmed).map(drop))),
        };
        let settled = !matches!(ended, Err((_, Err(_))));
        // What could not be put back stays on record, and the next change or repair settles it.
        let recorded = self.record(|candidates| {
            if settled {
                candidates.waiting = None;
            }
            candidates.reverted = Some(tried);
        });
        if let Err(error) = recorded {
            tracing::warn!(%error, "cannot record how the firewall change ended");
        }
        ended.map_err(|(error, restored)| {
            redacted(&match restored {
                Ok(()) => error,
                Err(restore) => format!("{error}; restore: {restore}"),
            })
        })
    }

    /// Saves `next`, which the Hub confirmed and the kernel holds, and ends the connections it takes the access from. On a
    /// shared host `ufw` takes its rules first, by `until`, and drops the others afterwards.
    fn take_on(
        &self,
        confirmed: &Stored,
        next: &Stored,
        changed: bool,
        until: Instant,
        before: Live,
    ) -> Result<Changed, String> {
        let mut added = ClusterLanSync::default();
        // A host that stopped being shared can still have rules left from then.
        if is_shared(next) || is_shared(confirmed) || self.candidates()?.cleaning.is_some() {
            added = self.add(next, Some(until))?;
        }
        added.changed |= changed;
        if !added.stale.is_empty() {
            self.start_cleaning(confirmed)?;
        }
        // The kernel holds `next`, as it was read back when it was loaded. So nobody comes in by the former table any more,
        // and nothing that the kernel fails at from here on is a reason to go back to it.
        self.start_replacing(before, loaded(&self.confirmed_firewall(next))?)?;
        self.keep(next)?;
        let mut changed = self.clean(added, confirmed, Some(until))?;
        // The new policy is saved. Connections that cannot be ended yet are no reason to give it up.
        if let Some(error) = self.revoke(next) {
            let what = "connections that lost their access may still run";
            changed.diagnostics.push(format!("{what}: {error}"));
        }
        Ok(changed)
    }

    /// Puts `confirmed` back after `next` failed with `error`, and answers the whole error.
    fn failed(&self, confirmed: &Stored, next: &Stored, error: String) -> String {
        redacted(
            &match self.put_back(confirmed, next.mode.unwrap_or_default(), None) {
                Ok(()) => error,
                Err(restore) => format!("{error}; restore: {restore}"),
            },
        )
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
            self.load_confirmed(&confirmed)?;
            self.revoke(&confirmed);
            return Ok(());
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
            self.revoke(&next);
            Ok(done)
        })
        .map_err(|error| self.failed(&confirmed, &next, error))
    }
}

/// Whether `ufw` decides beside the table of `stored`, so that Orbit keeps its Cluster LAN rules there too.
fn is_shared(stored: &Stored) -> bool {
    stored.mode == Some(PolicyMode::Coexist)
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
    let transport = facts.policy(confirmed.transport_ports, None, moved);
    Stored {
        rendered: Some(Rendered {
            policy: HostPolicy {
                wireguard_interface: transport.wireguard_interface,
                wireguard_ports: transport.wireguard_ports,
                isolates_peers: transport.isolates_peers,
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
