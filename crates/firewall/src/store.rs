//! The node's firewall policy and operator rules on disk and in the kernel, and the whole actions on them.
//!
//! The rules file (`rules.json` in a root-only folder) is the node's record of its operator rules: nftables forgets
//! every table at reboot, so the agent loads the table again when it starts before connecting to NATS
//! ([`Firewall::sync`]). Each action reads the file, changes the set, renders the whole table (including the host
//! floor and role ports in [`policy::PolicyMode::Enforce`]), replaces it in one atomic netlink batch, reads it back,
//! and only then writes the file. A repeat finds the table already right and changes nothing.
//!
//! The agent touches exactly one table, the one it is configured with, and no other.

use std::fs;
use std::path::{Path, PathBuf};

pub use orbit_proto::firewall::Report;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::Failure;
pub use crate::nft::Rule as LiveRule;
use crate::nft::{Chain, Ruleset};
use crate::policy;
use crate::rules::{self, FirewallRule, Identity, Verdict};

/// The rules file's name.
pub const RULES_FILE: &str = "rules.json";

/// What the kernel holds of one table, read back.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Live {
    /// Whether the table exists.
    pub present: bool,
    /// The table's comment.
    pub comment: Option<String>,
    /// Its chains, including the hook, priority and policy of each base chain.
    pub chains: Vec<Chain>,
    /// Its rules, chain by chain, in order.
    pub rules: Vec<LiveRule>,
    /// The packets each rule counted since the table was loaded, in the order of `rules`; none for a rule without a
    /// counter. [`matches`] ignores them.
    pub packets: Vec<Option<u64>>,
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
}

/// The rules file's content.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Stored {
    rules: Vec<FirewallRule>,
}

/// The firewall of one node. The caller serializes access across policy selection and mutation.
#[derive(Debug, Clone)]
pub struct Firewall<N> {
    /// The kernel.
    pub netfilter: N,
    /// The `inet` table the agent owns, such as `orbit_firewall`.
    pub table: String,
    /// The root-only folder of the rules file.
    pub dir: PathBuf,
    /// The node's host policy (default-drop on pure Orbit nodes, coexistence on hosts with an external active `ufw`).
    pub policy: policy::HostPolicy,
}

impl<N> Firewall<N> {
    /// Loads the stored operator rules and builds the exact table [`Firewall::sync`] would install,
    /// without touching the kernel or modifying any file.
    ///
    /// Returns the planned [`Ruleset`] (`None` only in [`policy::PolicyMode::Coexist`] with no
    /// operator rules) and the ordered operator rules.
    ///
    /// # Errors
    ///
    /// `firewall.input_invalid` or `firewall.store_failed`.
    pub fn plan(&self) -> Result<(Option<Ruleset>, Vec<FirewallRule>), Failure> {
        if !policy::table_name(&self.table) {
            return Err(Failure::from("firewall.input_invalid"));
        }
        let stored = load(&self.dir)?.unwrap_or_default();
        let ruleset = self.ruleset(&stored.rules)?;
        Ok((ruleset, rules::order(&stored.rules)))
    }

    /// The table the policy and rules render as; `None` only in [`policy::PolicyMode::Coexist`] with no operator rules
    /// and no Orbit Cluster LAN allow rules.
    fn ruleset(&self, rules: &[FirewallRule]) -> Result<Option<Ruleset>, Failure> {
        if self.policy.mode == policy::PolicyMode::Coexist
            && rules.is_empty()
            && !self.policy.has_coexist_rules()
        {
            return Ok(None);
        }
        let (input, forward) = rules::table_rules(rules);
        policy::render_with_policy(&self.table, &input, &forward, &self.policy)
            .map(Some)
            .map_err(Failure::from)
    }
}

impl<N: Netfilter> Firewall<N> {
    /// `firewall.allow` and `firewall.deny`: adds or updates one rule, then makes the table match.
    ///
    /// Reports whether the table changed and whether the node floor already provides the requested allow.
    ///
    /// # Errors
    ///
    /// Admission codes from [`rules::admit`] and those of [`Firewall::converge`].
    /// `firewall.allow_unavailable` when an external firewall owns inbound access.
    /// `firewall.protected_port` when a deny overlaps a `WireGuard` listen port in the host floor.
    pub fn ensure(&self, rule: FirewallRule) -> Result<Value, Failure> {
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
        let stored = load(&self.dir)?.unwrap_or_default();
        let protected = rule.action == Verdict::Allow
            && self
                .policy
                .opens_to_any(&rule.port, rules::protocols(rule.protocol))
            && !stored.rules.iter().any(|other| {
                other.id == rule.id
                    || other.identity() == rule.identity()
                    || (other.action == Verdict::Deny && rules::overlap(other, &rule))
            });
        let next = if protected {
            stored.rules
        } else {
            rules::admit(&stored.rules, rule)?
        };
        let changed = self.converge(&next)?;
        self.save(&next)?;
        let mut result = json!({"table": self.table, "changed": changed, "rules": next.len()});
        if protected {
            result["protected"] = true.into();
        }
        Ok(result)
    }

    /// `firewall.remove`: removes the rule with this identity, then makes the table match. In coexistence mode the
    /// table is removed with the last rule.
    ///
    /// Answers `{"table", "removed", "changed", "rules"}`; `removed` is false when no rule had the identity.
    ///
    /// # Errors
    ///
    /// Those of [`Firewall::converge`].
    pub fn remove(&self, identity: &Identity) -> Result<Value, Failure> {
        let stored = load(&self.dir)?.unwrap_or_default();
        let before = stored.rules.len();
        let next: Vec<FirewallRule> = stored
            .rules
            .into_iter()
            .filter(|r| r.identity() != *identity)
            .collect();
        let removed = next.len() != before;
        let changed = self.converge(&next)?;
        self.save(&next)?;
        Ok(
            json!({"table": self.table, "removed": removed, "changed": changed, "rules": next.len()}),
        )
    }

    /// `firewall.list`: the node's rules in the order the table checks them, and what the table holds.
    ///
    /// Answers `{"table", "present", "in_sync", "rules", "live"}`: `rules` are the recorded rules, `live` the table's
    /// input rules read back from their expressions, and `in_sync` whether the table is the one the rules render as.
    ///
    /// # Errors
    ///
    /// `firewall.store_failed` or `firewall.read_failed`.
    pub fn list(&self) -> Result<Report, Failure> {
        let stored = load(&self.dir)?.unwrap_or_default();
        let ruleset = self.ruleset(&stored.rules)?;
        let live = self.netfilter.read(&self.table)?;
        let in_sync = match &ruleset {
            None => !live.present,
            Some(ruleset) => matches(&live, ruleset),
        };
        let described: Vec<policy::LiveRule> = live
            .rules
            .iter()
            .filter_map(|r| policy::describe(&r.chain, &r.comment, &r.exprs))
            .collect();
        Ok(Report {
            table: self.table.clone(),
            present: live.present,
            in_sync,
            rules: rules::order(&stored.rules),
            live: described,
        })
    }

    /// Re-converges the live table against the current [`Self::policy`] and stored operator rules (for example after a
    /// role or `RoleSettings` change). Never modifies `rules.json`.
    ///
    /// # Errors
    ///
    /// `firewall.store_failed` or those of [`Firewall::converge`].
    pub fn sync(&self) -> Result<bool, Failure> {
        let stored = load(&self.dir)?.unwrap_or_default();
        self.converge(&stored.rules)
    }

    /// Makes the kernel's table match the rules and answers whether it changed anything. A table that already matches
    /// is left as it is, so its counters stay.
    ///
    /// # Errors
    ///
    /// `firewall.input_invalid` for a configured table name outside the shape, `firewall.read_failed`,
    /// `firewall.apply_failed`, and `firewall.verify_failed` when the table read back is not the one loaded.
    pub fn converge(&self, rules: &[FirewallRule]) -> Result<bool, Failure> {
        if !policy::table_name(&self.table) {
            return Err(Failure::from("firewall.input_invalid"));
        }
        let ruleset = self.ruleset(rules)?;
        let live = self.netfilter.read(&self.table)?;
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
                if matches(&live, &ruleset) {
                    return Ok(false);
                }
                self.netfilter.replace(&ruleset)?;
                if !matches(&self.netfilter.read(&self.table)?, &ruleset) {
                    return Err(Failure::new(
                        "firewall.verify_failed",
                        "the table read back differs",
                    ));
                }
                Ok(true)
            }
        }
    }

    fn save(&self, rules: &[FirewallRule]) -> Result<(), Failure> {
        let stored = Stored {
            rules: rules.to_vec(),
        };
        let bytes = serde_json::to_vec_pretty(&stored).expect("rules serialise");
        write_atomic(&self.dir, RULES_FILE, &bytes).map_err(|e| {
            Failure::new(
                "firewall.store_failed",
                format!("{}: {e}", self.dir.display()),
            )
        })
    }
}

/// The rules file; `None` when it does not exist.
fn load(dir: &Path) -> Result<Option<Stored>, Failure> {
    let path = dir.join(RULES_FILE);
    let text = match fs::read(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(Failure::new(
                "firewall.store_failed",
                format!("{}: {e}", path.display()),
            ));
        }
    };
    let stored: Stored = serde_json::from_slice(&text)
        .map_err(|e| Failure::new("firewall.store_failed", format!("{}: {e}", path.display())))?;
    Ok(Some(stored))
}

/// Chain dump order is immaterial. Rule order within each chain affects packet verdicts.
/// The decoder represents a counter by its presence, independent of packet and byte totals.
pub fn matches(live: &Live, ruleset: &Ruleset) -> bool {
    live.present
        && live.comment.as_deref() == Some(ruleset.comment.as_str())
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

/// Writes `name` in `dir` atomically and durably ([`orbit_atomic_file`]), creating `dir` (mode 0700) when needed. The
/// file is mode 0600.
fn write_atomic(dir: &Path, name: &str, bytes: &[u8]) -> std::io::Result<()> {
    orbit_atomic_file::publish_file(&dir.join(name), bytes, 0o600)
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
