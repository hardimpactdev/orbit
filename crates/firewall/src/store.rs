//! The node's firewall policy and operator rules on disk and in the kernel, and the whole actions on them.
//!
//! The rules file (`rules.json` in a root-only folder) is the node's record of its operator rules: nftables forgets
//! every table at reboot, so the agent loads the table again when it starts before connecting to NATS
//! ([`Firewall::restore`]). Each action reads the file, changes the set, renders the whole table (including the host
//! floor and role ports in [`policy::PolicyMode::Enforce`]), replaces it in one atomic netlink batch, reads it back,
//! and only then writes the file. A repeat finds the table already right and changes nothing.
//!
//! The agent touches exactly one table, the one it is configured with, and no other.

use std::fs;
use std::io::Write as _;
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::Failure;
use crate::nft::{Expr, Ruleset};
use crate::policy;
use crate::rules::{self, FirewallRule, Identity, Verdict};

/// The rules file's name.
pub const RULES_FILE: &str = "rules.json";

/// One rule of the live table: its chain, its comment and its expressions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveRule {
    /// The chain.
    pub chain: String,
    /// The comment.
    pub comment: String,
    /// The expressions, as far as [`crate::nft`] reads them back.
    pub exprs: Vec<Expr>,
}

/// What the kernel holds of one table, read back.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Live {
    /// Whether the table exists.
    pub present: bool,
    /// The table's comment.
    pub comment: Option<String>,
    /// Its rules, chain by chain, in order.
    pub rules: Vec<LiveRule>,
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

/// The Gateway's transport ports, also persisted with the operator rules for boot restore.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransportPorts {
    pub nats: Option<NonZeroU16>,
    pub agent_nats: NonZeroU16,
    pub wireguard: Option<NonZeroU16>,
}

/// A rule mutation and the transport settings from the same Gateway configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Mutation<T> {
    pub rule: T,
    pub ports: TransportPorts,
}

/// The firewall state reported by the node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub table: String,
    pub present: bool,
    pub in_sync: bool,
    pub rules: Vec<FirewallRule>,
    pub live: Vec<policy::LiveRule>,
}

/// The rules file's content.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ports: Option<TransportPorts>,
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
    /// Gateway transport settings supplied with this mutation.
    pub ports: Option<TransportPorts>,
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
    pub fn ensure(&self, rule: FirewallRule) -> Result<Value, Failure> {
        if rule.action == Verdict::Allow && self.policy.mode == policy::PolicyMode::Coexist {
            return Err(Failure::new(
                "firewall.allow_unavailable",
                "the external firewall controls inbound access on this node",
            ));
        }
        let stored = load(&self.dir)?.unwrap_or_default();
        let protected = rule.action == Verdict::Allow
            && self
                .policy
                .opens_to_any(&rule.port, rule.protocol.protocols())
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
        self.save(&next, self.ports.or(stored.ports))?;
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
    pub fn remove(&self, identity: Identity) -> Result<Value, Failure> {
        let stored = load(&self.dir)?.unwrap_or_default();
        let before = stored.rules.len();
        let next: Vec<FirewallRule> = stored
            .rules
            .into_iter()
            .filter(|r| r.identity() != identity)
            .collect();
        let removed = next.len() != before;
        let changed = self.converge(&next)?;
        self.save(&next, self.ports.or(stored.ports))?;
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

    /// At agent start (before connecting to NATS): restores the node's table in the kernel.
    ///
    /// In [`policy::PolicyMode::Enforce`], always converges the table even when no `rules.json` exists yet, so a pure
    /// Orbit node enforces default-drop from boot. In [`policy::PolicyMode::Coexist`], answers `None` when no
    /// `rules.json` exists so shared hosts without operator rules are left untouched.
    ///
    /// # Errors
    ///
    /// Those of [`Firewall::converge`].
    pub fn restore(&self) -> Result<Option<bool>, Failure> {
        match (self.policy.mode, load(&self.dir)?) {
            (policy::PolicyMode::Coexist, None) => Ok(None),
            (_, stored) => {
                let rules = stored.map(|s| s.rules).unwrap_or_default();
                self.converge(&rules).map(Some)
            }
        }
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

    /// The table the policy and rules render as; `None` only in [`policy::PolicyMode::Coexist`] with no operator rules.
    fn ruleset(&self, rules: &[FirewallRule]) -> Result<Option<Ruleset>, Failure> {
        if self.policy.mode == policy::PolicyMode::Coexist && rules.is_empty() {
            return Ok(None);
        }
        let (input, forward) = rules::table_rules(rules);
        policy::render_with_policy(&self.table, &input, &forward, &self.policy)
            .map(Some)
            .map_err(Failure::from)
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

    fn save(&self, rules: &[FirewallRule], ports: Option<TransportPorts>) -> Result<(), Failure> {
        let stored = Stored {
            ports,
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

/// Reads the last transport settings that were applied successfully.
/// # Errors
/// Returns an error when the rules file cannot be read or decoded.
pub fn stored_ports(dir: &Path) -> Result<Option<TransportPorts>, Failure> {
    Ok(load(dir)?.and_then(|stored| stored.ports))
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

/// Whether the live table is this ruleset: the same comment (the hash of its rules) and the same rules by chain and
/// comment, in order.
fn matches(live: &Live, ruleset: &Ruleset) -> bool {
    live.present
        && live.comment.as_deref() == Some(ruleset.comment.as_str())
        && live
            .rules
            .iter()
            .map(|r| (r.chain.as_str(), r.comment.as_str()))
            .eq(ruleset
                .rules
                .iter()
                .map(|r| (r.chain.as_str(), r.comment.as_str())))
}

fn sync_dir(dir: &Path) -> std::io::Result<()> {
    fs::File::open(dir)?.sync_all()
}

/// Writes `name` in `dir` through a synced temporary file and a rename, creating `dir` (mode 0700) when needed. The
/// file is mode 0600.
fn write_atomic(dir: &Path, name: &str, bytes: &[u8]) -> std::io::Result<()> {
    if !dir.exists() {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(dir)?;
    }
    let tmp = dir.join(format!(".{name}.tmp"));
    {
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    fs::rename(&tmp, dir.join(name))?;
    sync_dir(dir)
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
