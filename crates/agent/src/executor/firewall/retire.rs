//! `firewall.ufw.retire`: Orbit's own table decides on a shared host in place of `ufw`.
//!
//! The node never runs without one of the two. Under one turn, the agent
//!
//! 1. checks the order: the node is shared, its rules in `ufw` are those that somebody accepted, and its snapshot is newer
//!    than any the node has seen and gives a table that the kernel can hold;
//! 2. marks the attempt ([`Attempt`]), loads the enforced table beside `ufw`, installs the boot unit and asks the Hub over a
//!    new connection;
//! 3. looks at the rules once more, switches `ufw` off, and asks the Hub again: now the table decides alone;
//! 4. saves the policy, and takes the mark away. That one write is the end of it, and says so under the order's id.
//!
//! Whatever fails or cuts it off before that write, the attempt is undone, by the same process or by the next turn of
//! another. `ufw` is on again and answers for itself before the table and the boot unit go. When it does not come back, both
//! stay, and SSH with them: the mark stays too, the node reports `firewall.ufw_restore_failed`, and every turn tries it
//! again before anything else. The boot unit loads the table of a marked attempt, since `ufw` can be off then.
//!
//! While it is marked, every reader finds the policy from before ([`HostFirewall::load`]), and the node says that the
//! retirement is pending. Neither the mode nor the unit follows `ufw` meanwhile.
//!
//! The rules in `ufw` are never changed, neither Orbit's nor anyone's: they are there when somebody switches it on again.

use std::time::Duration;

use orbit_firewall::ufw_shim::{self, UFW_LIMIT, Unowned};
use orbit_proto::firewall::switch::{Failure, Phase, Retirement};
use orbit_proto::firewall::ufw::{MAX_REPLY_BYTES, Preflight, RETIRE_LIMIT};

use super::revoke::loaded;
use super::transaction::{failure_of, redacted, render};
use super::*;

/// The longest way back: `ufw` is asked twice and started anew, then the boot unit goes or is put right.
const UNDO: Duration = UFW_LIMIT
    .saturating_mul(2 + ufw_shim::LONGEST_STEP)
    .saturating_add(boot::LIMIT.saturating_mul(boot::COMMANDS));

/// The longest way through an order: its turn, an earlier attempt to undo, two looks at the rules, the boot unit, both
/// answers of the Hub, `ufw` off with the look after it, and the way back.
const SLOWEST: Duration = confirm::TURN
    .saturating_add(UNDO)
    .saturating_add(UFW_LIMIT.saturating_mul(2))
    .saturating_add(boot::LIMIT.saturating_mul(boot::COMMANDS))
    .saturating_add(orbit_proto::firewall::confirm::LIMIT.saturating_mul(2))
    .saturating_add(UFW_LIMIT.saturating_mul(2))
    .saturating_add(UNDO);

/// What the kernel, the files and killed programs take beside that.
const MARGIN: Duration = Duration::from_mins(2);

const _: () = assert!(SLOWEST.saturating_add(MARGIN).as_secs() <= RETIRE_LIMIT.as_secs());

/// An attempt that was neither kept nor undone yet, in `firewall/candidates.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Attempt {
    /// The confirmed policy from before.
    pub former: Stored,
    /// The policy that is to take its place, and protects the node until the attempt ends.
    pub candidate: Stored,
    /// `ufw` was told to stop, or is about to be. It can be found half stopped or half started then.
    stops_ufw: bool,
    /// The node had no boot unit before.
    adds_unit: bool,
    /// Why it is being undone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    failure: Option<Failure>,
}

impl<N: Copy> HostFirewall<'_, N> {
    /// The policy of a marked attempt, which protects the node until that ends.
    pub(super) fn protection(&self) -> Result<Option<Stored>, String> {
        Ok(self.candidates()?.attempt.map(|attempt| attempt.candidate))
    }

    fn unowned(&self) -> Result<Unowned, orbit_firewall::Failure> {
        let bridge = roles::instances::bridge(self.roles);
        self.ufw.unowned(&self.roles.prefix, &bridge)
    }

    /// `firewall.ufw.preflight`.
    pub(super) fn preflight(&self) -> Result<Preflight, String> {
        let Unowned { rules, digest } = self.unowned().map_err(|error| error.to_string())?;
        let shown = rules
            .iter()
            .map(|rule| ufw_shim::with_comment(rule, audit::plain));
        let preflight = Preflight {
            rules: shown.collect(),
            ufw_rules_sha256: digest,
        };
        let size = serde_json::to_vec(&preflight).map_or(usize::MAX, |bytes| bytes.len());
        if size > MAX_REPLY_BYTES {
            return Err(format!(
                "firewall.ufw_rules_too_large: the {} rules in ufw that are not Orbit's do not fit in one answer",
                preflight.rules.len()
            ));
        }
        Ok(preflight)
    }
}

impl<N: Kernel + Copy> HostFirewall<'_, N> {
    /// `firewall.ufw.retire`.
    pub(super) fn retire(&self, input: &Retire) -> Result<Value, ActionError> {
        if input.order.is_empty() {
            return Err(input_invalid());
        }
        let _turn = self.turn(confirm::TURN).map_err(store_failure)?;
        let ended = self.retire_in_turn(input);
        self.settle_beside();
        ended
    }

    fn retire_in_turn(&self, input: &Retire) -> Result<Value, ActionError> {
        // First what an earlier attempt left, which can be this very order's.
        let settled = self.settled(None);
        let sent = input.snapshot.applied();
        if let Some(last) = self.candidates().map_err(store_failure)?.retirement {
            if last.order == input.order {
                if last.candidate != sent {
                    return Err(ActionError::coded(
                        "firewall.revision_conflict",
                        "the order came before with another snapshot",
                    ));
                }
                return answer(last);
            }
            if last.candidate.revision >= sent.revision {
                return Err(ActionError::coded(
                    "firewall.revision_stale",
                    format_args!(
                        "revision {} is not newer than {}, which another order brought to retire ufw",
                        sent.revision, last.candidate.revision
                    ),
                ));
            }
        }
        let confirmed = settled.map_err(store_failure)?;
        let retirement = Retirement {
            order: input.order.clone(),
            candidate: sent,
            phase: Phase::Pending,
            failure: None,
        };
        self.record(|candidates| candidates.retirement = Some(retirement.clone()))
            .map_err(store_failure)?;
        let ended = match self.prepared(input, confirmed) {
            Err(error) => self.end_retirement(Phase::Reverted, Some(failure_of(&error))),
            Ok(mut attempt) => self
                .carry_out(&mut attempt, sent, input.ufw_rules_sha256)
                .or_else(|error| self.undo(&attempt, failure_of(&error))),
        };
        let retirement = self.candidates().map_err(store_failure)?.retirement;
        match (retirement, ended) {
            (Some(told), Ok(())) => answer(told),
            (Some(told), Err(_)) if told.failure.is_some() => answer(told),
            // Not even that could be written down. The next turn finds the order still open, and settles it.
            (_, ended) => Err(store_failure(ended.err().unwrap_or_default())),
        }
    }

    /// Checks everything about the order that can be checked before anything changes.
    fn prepared(&self, input: &Retire, former: Stored) -> Result<Attempt, ActionError> {
        if former.mode != Some(PolicyMode::Coexist) {
            return Err(ActionError::coded(
                "firewall.coexist_required",
                "ufw does not decide on this node",
            ));
        }
        let candidates = self.candidates().map_err(store_failure)?;
        if candidates.is_ordering() {
            return Err(ActionError::coded(
                "firewall.busy",
                "a change of the node's roles is still running",
            ));
        }
        if candidates.is_pending() {
            return Err(ActionError::coded(
                "firewall.unconfirmed",
                "ufw still has to delete rules that the confirmed firewall takes away",
            ));
        }
        let snapshot = &input.snapshot;
        if !former.is_older_than(snapshot)? {
            return Err(ActionError::coded(
                "firewall.revision_stale",
                format_args!("the node holds revision {} already", snapshot.revision),
            ));
        }
        if snapshot.access.unwrap_or_default() != former.access() {
            return Err(input_invalid());
        }
        let allows = snapshot
            .rules
            .iter()
            .filter(|rule| rule.action == rules::Verdict::Allow);
        let known: BTreeSet<u64> = allows.clone().map(|rule| rule.id).collect();
        let mut new = allows.filter(|rule| !former.rules.contains(rule));
        if !input.allows.is_subset(&known) || new.any(|rule| !input.allows.contains(&rule.id)) {
            return Err(input_invalid());
        }
        // The enforced table is rendered on all that the node says. What the Hub did not confirm of that, such as a role
        // whose installation failed, has no effect while `ufw` decides, and must not get one by the way.
        if self.has_put_back(&candidates, &former) {
            return Err(ActionError::coded(
                "firewall.unconfirmed",
                "a change of the node's roles or settings failed and was put back: repeat it or converge the node first",
            ));
        }
        let facts = self.facts(PolicyMode::Enforce);
        let candidate = render(former.with(snapshot, self.zones)?, facts, None);
        let planned = self.confirmed_firewall(&candidate);
        planned.policy.check_strict().map_err(failure)?;
        for rule in &candidate.rules {
            planned.admission(rule).map_err(failure)?;
        }
        planned.plan().map_err(failure)?;
        let Some(systemd) = &self.systemd else {
            return Err(unit_failed("systemd does not run this agent"));
        };
        self.accepts(input.ufw_rules_sha256)?;
        Ok(Attempt {
            former,
            candidate,
            stops_ufw: false,
            adds_unit: !systemd.has(&self.roles.prefix),
            failure: None,
        })
    }

    /// Refuses rules in `ufw` that are not those with the digest `accepted`.
    fn accepts(&self, accepted: Digest) -> Result<(), ActionError> {
        let held = self.unowned().map_err(failure)?;
        if held.digest == accepted {
            return Ok(());
        }
        Err(ActionError::coded(
            "firewall.ufw_rules_changed",
            "the rules in ufw that are not Orbit's are not the accepted ones",
        ))
    }

    /// Retires `ufw`. After an error the attempt has to be undone.
    fn carry_out(
        &self,
        attempt: &mut Attempt,
        applied: Applied,
        accepted: Digest,
    ) -> Result<(), ActionError> {
        let protect = |attempt: &Attempt| self.load_kernel(&attempt.candidate).map(drop);
        let before = self.live(&attempt.former).map_err(store_failure)?;
        self.mark(attempt).map_err(store_failure)?;
        protect(attempt).map_err(store_failure)?;
        self.verify_unit()?;
        self.ask(applied, Instant::now() + self.limit)
            .map_err(store_failure)?;

        // The Hub had its time to answer, and so had everybody to change `ufw` or the table.
        self.accepts(accepted)?;
        protect(attempt).map_err(store_failure)?;
        attempt.stops_ufw = true;
        self.mark(attempt).map_err(store_failure)?;
        self.ufw
            .disable()
            .map_err(|error| ActionError::coded("firewall.ufw_disable_failed", error))?;
        protect(attempt).map_err(store_failure)?;
        self.ask(applied, Instant::now() + self.limit)
            .map_err(store_failure)?;

        let after = loaded(&self.confirmed_firewall(&attempt.candidate));
        after
            .and_then(|after| self.start_replacing(before, after))
            .and_then(|()| self.keep(&attempt.candidate))
            .and_then(|()| self.end_retirement(Phase::Confirmed, None))
            .map_err(store_failure)?;
        self.revoke(&attempt.candidate);
        Ok(())
    }

    /// Installs the boot unit and looks whether the next boot runs it.
    fn verify_unit(&self) -> Result<(), ActionError> {
        let Some(systemd) = &self.systemd else {
            return Err(unit_failed("systemd does not run this agent"));
        };
        let prefix = &self.roles.prefix;
        let unit = systemd
            .install(prefix)
            .and_then(|_| systemd.observe(prefix))
            .map_err(unit_failed)?;
        if unit.state == orbit_proto::firewall::BootUnitState::Enabled {
            Ok(())
        } else {
            Err(unit_failed("the next boot does not run it"))
        }
    }

    /// Ends the last retirement and takes the mark of its attempt away, in one write.
    fn end_retirement(&self, phase: Phase, failure: Option<Failure>) -> Result<(), String> {
        self.record(|candidates| {
            let attempt = candidates.attempt.take();
            if let (Phase::Confirmed, Some(attempt)) = (phase, attempt)
                && let Some(rendered) = attempt.candidate.rendered
            {
                candidates.confirm_facts(rendered.facts);
            }
            if let Some(retirement) = &mut candidates.retirement {
                retirement.phase = phase;
                retirement.failure = failure;
            }
        })
    }

    /// Settles what an earlier turn left open: it undoes a marked attempt, and closes an order that was cut off before it
    /// changed anything. Fails while the attempt cannot be undone, and so does everything that needs the turn.
    pub(super) fn settle_retirement(&self) -> Result<(), String> {
        let candidates = self.candidates()?;
        let cut_off = || Failure {
            code: "firewall.ufw_retire_interrupted".into(),
            reason: "firewall.ufw_retire_interrupted: the agent stopped before ufw was retired"
                .into(),
        };
        if let Some(attempt) = candidates.attempt {
            tracing::warn!("undoing a retirement of ufw that did not end");
            let why = attempt.failure.clone().unwrap_or_else(cut_off);
            return self.undo(&attempt, why);
        }
        match candidates.retirement {
            Some(open) if open.phase == Phase::Pending => {
                self.end_retirement(Phase::Reverted, Some(cut_off()))
            }
            _ => Ok(()),
        }
    }

    /// Undoes `attempt`, which failed with `failure`. When that is not possible yet, the attempt stays marked and the
    /// retirement pending, with the reason for that.
    fn undo(&self, attempt: &Attempt, failure: Failure) -> Result<(), String> {
        let mut attempt = Attempt {
            failure: Some(failure.clone()),
            ..attempt.clone()
        };
        let still_open = |attempt: &Attempt, failure: Option<Failure>| {
            self.record(|candidates| {
                candidates.attempt = Some(Box::new(attempt.clone()));
                if let Some(retirement) = &mut candidates.retirement {
                    retirement.phase = Phase::Pending;
                    retirement.failure = failure.or(retirement.failure.take());
                }
            })
        };
        if let Err(error) = still_open(&attempt, None) {
            tracing::warn!(%error, "cannot record why the retirement of ufw is undone");
        }
        let undone = self
            .go_back(&mut attempt)
            .and_then(|()| self.end_retirement(Phase::Reverted, Some(failure.clone())));
        if let Err(error) = &undone {
            let blocked = failure_of(&store_failure(format!(
                "{error}; the retirement was undone because of {}",
                failure.reason
            )));
            if let Err(error) = still_open(&attempt, Some(blocked)) {
                tracing::warn!(%error, "cannot record why the retirement of ufw cannot be undone");
            }
        }
        undone.map_err(|error| redacted(&error))
    }

    /// Makes sure that `ufw` is active with all of its rules, and has the enforced table loaded for as long as it may not be.
    ///
    /// Starting `ufw` anew stops it first. So that is only for one that was told to stop, or that says itself that it is
    /// off. An answer that cannot be read says neither: then `ufw` is left as it is.
    fn bring_ufw_back(&self, attempt: &mut Attempt) -> Result<(), String> {
        if !attempt.stops_ufw {
            match self.ufw.is_active() {
                Ok(true) => return Ok(()),
                Ok(false) => {}
                Err(error) => {
                    self.load_kernel(&attempt.candidate)?;
                    return Err(format!("cannot tell whether ufw is active: {error}"));
                }
            }
        }
        if let Err(error) = self.load_kernel(&attempt.candidate)
            && !matches!(self.ufw.is_active(), Ok(false))
        {
            // `ufw` may still protect the node, and nothing else would while it starts anew.
            return Err(error);
        }
        // From here on `ufw` can be found half started, which looks like an active one.
        attempt.stops_ufw = true;
        self.mark(attempt)?;
        self.ufw.restore().map_err(|error| error.to_string())
    }

    /// Keeps `attempt` on record, for whoever has to undo it.
    fn mark(&self, attempt: &Attempt) -> Result<(), String> {
        self.record(|candidates| candidates.attempt = Some(Box::new(attempt.clone())))
    }

    /// Brings everything back as it was before `attempt`: `ufw` first, and the enforced table goes only once `ufw` is
    /// active.
    fn go_back(&self, attempt: &mut Attempt) -> Result<(), String> {
        if let Err(error) = self.bring_ufw_back(attempt) {
            if let Some(systemd) = &self.systemd
                && let Err(error) = systemd.install(&self.roles.prefix)
            {
                tracing::warn!(%error, "cannot keep the firewall boot unit");
            }
            return Err(format!(
                "firewall.ufw_restore_failed: nobody can tell that ufw protects this node again, so Orbit's own table stays: {error}"
            ));
        }
        self.load_kernel(&attempt.former)?;
        self.keep(&attempt.former)?;
        // Without the mark the unit does nothing on a shared host, so one that systemd does not let go of holds up nothing.
        if attempt.adds_unit
            && let Some(systemd) = &self.systemd
            && let Err(error) = systemd.remove(&self.roles.prefix)
        {
            tracing::warn!(%error, "cannot remove the firewall boot unit; the next change, repair or start tries again");
        }
        self.revoke(&attempt.former);
        Ok(())
    }
}

/// What the node answers about a retirement that began, as often as it is asked.
fn answer(retirement: Retirement) -> Result<Value, ActionError> {
    let told = json!(retirement);
    if retirement.phase == Phase::Confirmed {
        return Ok(told);
    }
    let failure = retirement.failure.unwrap_or_else(|| Failure {
        code: "firewall.busy".into(),
        reason: "firewall.busy: the retirement of ufw has yet to end".into(),
    });
    Err(
        ActionError::from_parts(failure.reason, Some(failure.code), None)
            .with_details(json!({ "retirement": told })),
    )
}

fn unit_failed(error: impl std::fmt::Display) -> ActionError {
    ActionError::coded("firewall.boot_unit_failed", error)
}

#[cfg(test)]
#[path = "retire_tests.rs"]
pub(super) mod tests;
