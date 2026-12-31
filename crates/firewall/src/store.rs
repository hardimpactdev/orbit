//! One node's firewall table: rendered from its host policy and operator rules, compared with the kernel and loaded.
//!
//! A change renders the whole table (including the host floor and role ports in [`policy::PolicyMode::Enforce`]),
//! replaces it in one atomic netlink batch and reads it back. A repeat finds the table already right and changes nothing.
//! The caller keeps the rules on disk: nftables forgets every table at reboot, so the agent loads the table again when it
//! starts, before it connects to NATS ([`Firewall::sync`]).
//!
//! The agent touches exactly one table, the one it is configured with, and no other.

use std::collections::BTreeSet;

use orbit_proto::firewall::Applied;
pub use orbit_proto::firewall::Report;
use serde::{Deserialize, Serialize};

use crate::Failure;
pub use crate::nft::Rule as LiveRule;
use crate::nft::{Chain, Element, Ruleset, Set, SetKind};
use crate::policy::{self, grants, grants::Grant};
use crate::rules::{self, FirewallRule, Verdict};

/// What the kernel holds of one table, read back.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Live {
    /// Whether the table exists.
    pub present: bool,
    /// The table's comment.
    pub comment: Option<String>,
    /// Its sets.
    pub sets: Vec<Set>,
    /// The elements of the sets that no rule fills, each with the name of its set.
    pub elements: Vec<(String, Element)>,
    /// Its chains, including the hook, priority and policy of each base chain.
    pub chains: Vec<Chain>,
    /// Its rules, chain by chain, in order.
    pub rules: Vec<LiveRule>,
    /// The packets each rule counted since the table was loaded, in the order of `rules`; none for a rule without a
    /// counter. [`matches`] ignores them.
    pub packets: Vec<Option<u64>>,
}

impl From<&Ruleset> for Live {
    /// What the kernel holds once it took `ruleset`.
    fn from(ruleset: &Ruleset) -> Self {
        Self {
            present: true,
            comment: Some(ruleset.comment.clone()),
            sets: ruleset.sets.clone(),
            elements: ruleset.elements.clone(),
            chains: ruleset.chains.clone(),
            rules: ruleset.rules.clone(),
            packets: Vec::new(),
        }
    }
}

impl Live {
    fn is_timed(&self, set: &str) -> bool {
        let mut sets = self.sets.iter();
        sets.any(|known| known.name == set && known.kind == SetKind::Timed)
    }

    /// This table with `grants` open as well.
    ///
    /// # Errors
    ///
    /// `firewall.input_invalid` for a bad interface name.
    pub fn with_grants(&self, grants: &[Grant]) -> Result<Self, Failure> {
        let mut out = self.without_grants(grants)?;
        out.elements.extend(grants::elements(grants)?);
        Ok(out)
    }

    /// This table without `grants`.
    ///
    /// # Errors
    ///
    /// As [`Self::with_grants`].
    pub fn without_grants(&self, grants: &[Grant]) -> Result<Self, Failure> {
        let closed = grants::elements(grants)?;
        let mut out = self.clone();
        out.elements
            .retain(|(set, held)| !closed.iter().any(|(of, e)| of == set && e.key == held.key));
        Ok(out)
    }

    /// Lets in whom a temporary element of `other` lets in, beside everyone else.
    pub fn let_in(&mut self, other: &Self) {
        for (set, element) in &other.elements {
            let mut held = self.elements.iter();
            if self.is_timed(set) && !held.any(|(of, held)| of == set && held.key == element.key) {
                self.elements.push((set.clone(), element.clone()));
            }
        }
    }
}

/// How the store reaches the kernel: the node's netlink in production, a double in the tests.
pub trait Netfilter {
    /// Replaces the ruleset's table in one transaction.
    ///
    /// # Errors
    ///
    /// `firewall.apply_failed` when the kernel refuses the batch; nothing changed then.
    fn replace(&self, ruleset: &Ruleset) -> Result<(), Failure>;
    /// Deletes one table when it exists.
    ///
    /// # Errors
    ///
    /// `firewall.apply_failed`.
    fn remove(&self, table: &str) -> Result<(), Failure>;
    /// Reads one table.
    ///
    /// # Errors
    ///
    /// `firewall.read_failed`.
    fn read(&self, table: &str) -> Result<Live, Failure>;
    /// Puts `add` into one set of a table, in place of elements with the same keys, and takes `remove` out, in one
    /// transaction that changes nothing else.
    ///
    /// # Errors
    ///
    /// `firewall.apply_failed` when the kernel refuses the batch; nothing changed then.
    fn change_elements(
        &self,
        table: &str,
        set: &str,
        add: &[Element],
        remove: &[Element],
    ) -> Result<(), Failure>;
}

/// The firewall of one node. The caller serializes access across policy selection and mutation.
#[derive(Debug, Clone)]
pub struct Firewall<N> {
    /// The kernel.
    pub netfilter: N,
    /// The `inet` table the agent owns, such as `orbit_firewall`.
    pub table: String,
    /// The node's operator rules.
    pub rules: Vec<FirewallRule>,
    /// The node's host policy (default-drop on pure Orbit nodes, coexistence on hosts with an external active `ufw`).
    pub policy: policy::HostPolicy,
    /// What is left of an emergency opening, which every load of the table takes along.
    pub emergency: Option<policy::emergency::Opening>,
    /// The temporary grants with the time each has left, which every load of the table takes along.
    pub grants: Vec<Grant>,
}

/// How the node's own policy answers a rule an operator adds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Admission {
    /// The rule joins the node's rules.
    Rule,
    /// The host floor already opens the port to any source: the node keeps its rules as they are.
    Protected,
}

impl<N> Firewall<N> {
    /// Checks `rule`, which an operator adds beside [`Self::rules`], against the node's own policy.
    ///
    /// # Errors
    ///
    /// `firewall.allow_unavailable` when an external firewall owns inbound access.
    /// `firewall.protected_port` when a deny overlaps a `WireGuard` listen port in the host floor.
    pub fn admission(&self, rule: &FirewallRule) -> Result<Admission, Failure> {
        if rule.action == Verdict::Allow && self.policy.mode == policy::PolicyMode::Coexist {
            return Err(Failure::new(
                "firewall.allow_unavailable",
                "the external firewall controls inbound access on this node",
            ));
        }
        if rule.action == Verdict::Deny && self.policy.covers_wireguard_port(&rule.port) {
            return Err(Failure::new(
                "firewall.protected_port",
                "a deny would overlap a WireGuard port in the node's firewall floor",
            ));
        }
        let protected = rule.action == Verdict::Allow
            && self
                .policy
                .opens_to_any(&rule.port, rules::protocols(rule.protocol))
            && !self.rules.iter().any(|other| {
                other.id == rule.id
                    || other.identity() == rule.identity()
                    || (other.action == Verdict::Deny && rules::overlap(other, rule))
            });
        Ok(if protected {
            Admission::Protected
        } else {
            Admission::Rule
        })
    }

    /// The exact table [`Firewall::sync`] would install, without touching the kernel.
    ///
    /// Returns the planned [`Ruleset`] (`None` only in [`policy::PolicyMode::Coexist`] with no
    /// operator rules) and the ordered operator rules.
    ///
    /// # Errors
    ///
    /// `firewall.input_invalid`.
    pub fn plan(&self) -> Result<(Option<Ruleset>, Vec<FirewallRule>), Failure> {
        if !policy::table_name(&self.table) {
            return Err(Failure::from("firewall.input_invalid"));
        }
        let nothing = Live::default();
        Ok((self.ruleset(&nothing)?, rules::order(&self.rules)))
    }

    /// The elements of the grants. One whose interface is not known stays where `live` has it.
    fn granted(&self, live: &Live) -> Result<Vec<(String, Element)>, Failure> {
        let mut placed = self.grants.clone();
        for grant in &mut placed {
            if grant.interface.is_none() {
                grant.interface = grant.interface_in(&live.elements);
            }
        }
        grants::elements(&placed)
    }

    /// The table the policy and rules render as; `None` only in [`policy::PolicyMode::Coexist`] with no operator rules
    /// and no Orbit Cluster LAN allow rules. It takes the place of the table `live`.
    fn ruleset(&self, live: &Live) -> Result<Option<Ruleset>, Failure> {
        if self.policy.mode == policy::PolicyMode::Coexist
            && self.rules.is_empty()
            && !self.policy.has_coexist_rules()
        {
            return Ok(None);
        }
        let (input, forward) = rules::table_rules(&self.rules);
        let mut ruleset = policy::render_with_policy(&self.table, &input, &forward, &self.policy)?;
        if self.policy.mode == policy::PolicyMode::Enforce {
            if let Some(emergency) = &self.emergency {
                ruleset.elements.extend(emergency.elements()?);
            }
            ruleset.elements.extend(self.granted(live)?);
        }
        Ok(Some(ruleset))
    }
}

/// How the live table compares with the wanted one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Observed {
    /// Whether it is the table the policy and rules render as.
    pub in_sync: bool,
    /// Whether an emergency opening is live.
    pub emergency: bool,
}

impl<N: Netfilter> Firewall<N> {
    /// `firewall.list`: the node's rules in the order the table checks them, and what the table holds.
    ///
    /// `rules` are the recorded rules, `live` the table's input rules read back from their expressions, `in_sync` whether
    /// the table is the one the rules render as, and `applied` the snapshot the rules come from. What the node keeps beside
    /// them, such as a change that waits for the Hub, is the caller's to add.
    ///
    /// # Errors
    ///
    /// `firewall.read_failed`.
    pub fn list(&self, applied: Option<Applied>) -> Result<Report, Failure> {
        let live = self.netfilter.read(&self.table)?;
        let in_sync = self.is(&live)?;
        let described: Vec<policy::LiveRule> = live
            .rules
            .iter()
            .filter_map(|r| policy::describe(&r.chain, &r.comment, &r.exprs))
            .collect();
        Ok(Report {
            table: self.table.clone(),
            present: live.present,
            in_sync,
            rules: rules::order(&self.rules),
            live: described,
            applied,
            ssh_ports: Some(self.policy.ssh_ports.iter().copied().collect()),
            mode: None,
            access: None,
            switch: None,
            retirement: None,
            unconfirmed: None,
            pending: false,
            busy: false,
        })
    }

    /// Whether `live` is the table the policy and rules render as.
    fn is(&self, live: &Live) -> Result<bool, Failure> {
        Ok(match &self.ruleset(live)? {
            None => !live.present,
            Some(ruleset) => matches(live, ruleset),
        })
    }

    /// Compares the live table with the wanted one, changing nothing.
    ///
    /// # Errors
    ///
    /// `firewall.input_invalid`, `firewall.read_failed`.
    pub fn observe(&self) -> Result<Observed, Failure> {
        let live = self.netfilter.read(&self.table)?;
        Ok(Observed {
            in_sync: self.is(&live)?,
            emergency: live.elements.iter().any(|(set, element)| {
                policy::emergency::opens(set) && element.expires_ms != Some(0)
            }),
        })
    }

    /// Loads the table even when it matches already: a match says nothing about an emergency opening.
    ///
    /// # Errors
    ///
    /// As [`Self::sync`].
    pub fn reload(&self) -> Result<(), Failure> {
        let live = self.netfilter.read(&self.table)?;
        match self.ruleset(&live)? {
            Some(ruleset) => self.load(&ruleset),
            None => self.sync().map(drop),
        }
    }

    /// Makes the kernel hold exactly [`Self::grants`], and answers whether it changed anything. Only the elements that
    /// differ change, never the table. A table that has no set for them, because it is another build's or was never
    /// loaded, is loaded whole.
    ///
    /// # Errors
    ///
    /// As [`Self::sync`].
    pub fn sync_grants(&self) -> Result<bool, Failure> {
        let live = self.netfilter.read(&self.table)?;
        if live.sets.contains(&grants::set()) {
            self.place_grants(&live)
        } else {
            self.sync()
        }
    }

    /// Whether a grant is not in the kernel although its interface is known: it came up after the table was loaded, or
    /// could not be found out then. [`Self::observe`] says nothing about a grant that ends.
    ///
    /// # Errors
    ///
    /// As [`Self::observe`].
    pub fn lacks_grants(&self) -> Result<bool, Failure> {
        let live = self.netfilter.read(&self.table)?;
        let has_set = live.sets.contains(&grants::set());
        Ok(has_set && !missing(&live, &self.granted(&live)?).is_empty())
    }

    fn place_grants(&self, live: &Live) -> Result<bool, Failure> {
        let wanted = self.granted(live)?;
        let add = missing(live, &wanted);
        let remove: Vec<Element> = granted_in(live)
            .filter(|held| !wanted.iter().any(|(_, wanted)| wanted.key == held.key))
            .cloned()
            .collect();
        if add.is_empty() && remove.is_empty() {
            return Ok(false);
        }
        self.netfilter
            .change_elements(&self.table, grants::SET, &add, &remove)?;
        Ok(true)
    }

    fn load(&self, ruleset: &Ruleset) -> Result<(), Failure> {
        self.netfilter.replace(ruleset)?;
        if matches(&self.netfilter.read(&self.table)?, ruleset) {
            return Ok(());
        }
        Err(Failure::new(
            "firewall.verify_failed",
            "the table read back differs",
        ))
    }

    /// Makes the kernel's table match the policy, rules and grants, and answers whether it changed anything. A table that
    /// already matches is left as it is, so its counters stay.
    ///
    /// # Errors
    ///
    /// `firewall.input_invalid` for a configured table name outside the shape, `firewall.read_failed`,
    /// `firewall.apply_failed`, and `firewall.verify_failed` when the table read back is not the one loaded.
    pub fn sync(&self) -> Result<bool, Failure> {
        if !policy::table_name(&self.table) {
            return Err(Failure::from("firewall.input_invalid"));
        }
        let live = self.netfilter.read(&self.table)?;
        let ruleset = self.ruleset(&live)?;
        match ruleset {
            None => {
                if !live.present {
                    return Ok(false);
                }
                self.netfilter.remove(&self.table)?;
                if self.netfilter.read(&self.table)?.present {
                    return Err(Failure::new(
                        "firewall.verify_failed",
                        "the table is still there",
                    ));
                }
                Ok(true)
            }
            Some(ruleset) => {
                if matches_apart_from_grants(&live, &ruleset) {
                    // A grant comes or goes on its own, also one that stays and is missing.
                    return if ruleset.sets.contains(&grants::set()) {
                        self.place_grants(&live)
                    } else {
                        Ok(false)
                    };
                }
                self.load(&ruleset)?;
                Ok(true)
            }
        }
    }
}

/// The grants that `live` holds.
fn granted_in(live: &Live) -> impl Iterator<Item = &Element> {
    let elements = live.elements.iter();
    elements
        .filter(|(set, element)| set == grants::SET && element.expires_ms != Some(0))
        .map(|(_, element)| element)
}

/// Those of the `wanted` grants that `live` does not hold, or with another end.
fn missing(live: &Live, wanted: &[(String, Element)]) -> Vec<Element> {
    let wanted = wanted.iter().map(|(_, element)| element);
    wanted
        .filter(|element| !granted_in(live).any(|held| is_same(held, element)))
        .cloned()
        .collect()
}

/// Whether the kernel's element `held` is `wanted`, with the same end. The time left says nothing about that: both count
/// down, and are read a moment apart.
fn is_same(held: &Element, wanted: &Element) -> bool {
    held.key == wanted.key
        && held.comment == wanted.comment
        && held.expires_ms.is_some() == wanted.expires_ms.is_some()
}

/// [`matches`], whatever grants either of them holds.
fn matches_apart_from_grants(live: &Live, ruleset: &Ruleset) -> bool {
    let (mut live, mut ruleset) = (live.clone(), ruleset.clone());
    for elements in [&mut live.elements, &mut ruleset.elements] {
        elements.retain(|(set, _)| set != grants::SET);
    }
    matches(&live, &ruleset)
}

/// Chain dump order is immaterial. Rule order within each chain affects packet verdicts.
/// The decoder represents a counter by its presence, independent of packet and byte totals.
/// An element that expires is an emergency opening or a temporary grant and no part of the policy. Those that stay are the
/// wanted ones, each in its own set.
pub fn matches(live: &Live, ruleset: &Ruleset) -> bool {
    // The kernel may dump an element twice.
    fn fixed(elements: &[(String, Element)]) -> BTreeSet<(&str, &[u8])> {
        elements
            .iter()
            .filter(|(_, element)| element.expires_ms.is_none())
            .map(|(set, element)| (set.as_str(), element.key.as_slice()))
            .collect()
    }
    live.present
        && live.comment.as_deref() == Some(ruleset.comment.as_str())
        && live.sets.len() == ruleset.sets.len()
        && ruleset.sets.iter().all(|set| live.sets.contains(set))
        && fixed(&live.elements) == fixed(&ruleset.elements)
        && live.chains.len() == ruleset.chains.len()
        && live.rules.len() == ruleset.rules.len()
        && ruleset.chains.iter().all(|chain| {
            live.chains.contains(chain)
                && live
                    .rules
                    .iter()
                    .filter(|r| r.chain == chain.name)
                    .eq(ruleset.rules.iter().filter(|r| r.chain == chain.name))
        })
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
