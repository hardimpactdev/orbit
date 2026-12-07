//! The node's operator rules on disk and in the kernel, and the whole actions on them.
//!
//! The rules file (`rules.json` in a root-only folder) is the node's record of its rules, as ufw keeps
//! `/etc/ufw/user.rules`: nftables forgets every table at reboot, so the agent loads the file again when it starts
//! ([`Firewall::restore`]). Each action reads the file, checks UFW state (mirroring `allow` rules into UFW under
//! Orbit's own comment marker when UFW is active, and refusing when UFW state cannot be read), renders the whole
//! nftables table, replaces it in one atomic netlink batch, applies any UFW mirror changes, reads back both, and only
//! then writes the file. A repeat finds both already right and changes nothing.
//!
//! The agent touches exactly one nftables table and only UFW rules carrying its own comment marker.
//!
//! Ported from the old Orbit agent's `crates/firewall/src/store.rs` (the atomic write and the `Netfilter` seam). Left
//! out: generations, pending and confirm, rollback and the boot fallback, which belong to the whole-node policy.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::Failure;
use crate::nft::{Expr, Ruleset};
use crate::policy;
use crate::rules::{self, FirewallRule, Verdict};
use crate::ufw::{self, Ufw};

/// One action at a time per process: each reads the file and the table, then writes both.
static LOCK: Mutex<()> = Mutex::new(());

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

/// The rules file's content.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    rules: Vec<FirewallRule>,
}

/// The firewall of one node: its table, its UFW marker prefix, its rules folder, the kernel, and UFW.
#[derive(Debug, Clone)]
pub struct Firewall<N, U> {
    /// The kernel.
    pub netfilter: N,
    /// UFW on the node (for mirroring `allow` rules when UFW is active).
    pub ufw: U,
    /// The `inet` table the agent owns, such as `orbit_firewall`.
    pub table: String,
    /// Comment prefix for mirrored UFW rules, such as `orbit:rule-` or `orbit-omega:rule-`.
    pub comment_prefix: String,
    /// The root-only folder of the rules file.
    pub dir: PathBuf,
}

impl<N: Netfilter, U: Ufw> Firewall<N, U> {
    /// `firewall.allow` and `firewall.deny`: adds or updates one rule, then makes the table and UFW mirror match.
    ///
    /// Answers `{"table", "changed", "rules"}`; `changed` is false when both the table and UFW already held the rule.
    ///
    /// # Errors
    ///
    /// The input's codes ([`rules::rule_input`]), admission's ([`rules::admit`]), UFW's (`firewall.ufw_read_failed`,
    /// `firewall.rule_foreign`, `firewall.ufw_apply_failed`, `firewall.ufw_verify_failed`), and those of
    /// [`Firewall::converge`].
    pub fn ensure(&self, action: Verdict, params: &Value) -> Result<Value, Failure> {
        let rule = rules::rule_input(action, params)?;
        let _guard = LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let stored = self.load()?.unwrap_or_default();
        let next = rules::admit(&stored.rules, rule)?;
        let changed = self.apply_with_rollback(&stored.rules, &next)?;
        self.save(&next)?;
        Ok(json!({"table": self.table, "changed": changed, "rules": next.len()}))
    }

    /// `firewall.remove`: removes the rule with this identity, then makes the table and UFW mirror match. With no rule
    /// left the table goes too.
    ///
    /// Answers `{"table", "removed", "changed", "rules"}`; `removed` is false when no rule had the identity.
    ///
    /// # Errors
    ///
    /// The input's codes ([`rules::identity_input`]), UFW's, and those of [`Firewall::converge`].
    pub fn remove(&self, params: &Value) -> Result<Value, Failure> {
        let identity = rules::identity_input(params)?;
        let _guard = LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let stored = self.load()?.unwrap_or_default();
        let before = stored.rules.len();
        let next: Vec<FirewallRule> = stored
            .rules
            .iter()
            .filter(|r| r.identity() != identity)
            .cloned()
            .collect();
        let removed = next.len() != before;
        let changed = self.apply_with_rollback(&stored.rules, &next)?;
        self.save(&next)?;
        Ok(
            json!({"table": self.table, "removed": removed, "changed": changed, "rules": next.len()}),
        )
    }

    /// `firewall.list`: the node's rules in the order the table checks them, what the table holds, and UFW's owned
    /// mirror rules when UFW is active.
    ///
    /// Answers `{"table", "present", "in_sync", "rules", "live", "ufw"}`: `rules` are the recorded rules, `live` the
    /// table's input rules read back from their expressions, `ufw` the active flag, IPv6 flag, and owned mirror lines,
    /// and `in_sync` whether both the table and any active UFW mirror match the recorded rules.
    ///
    /// # Errors
    ///
    /// `firewall.store_failed`, `firewall.read_failed`, or `firewall.ufw_read_failed`.
    pub fn list(&self) -> Result<Value, Failure> {
        let _guard = LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let stored = self.load()?.unwrap_or_default();
        let ruleset = self.ruleset(&stored.rules)?;
        let live = self.netfilter.read(&self.table)?;
        let nft_in_sync = match &ruleset {
            None => !live.present,
            Some(ruleset) => matches(&live, ruleset),
        };
        let ufw_state = ufw::inspect(&self.ufw)?;
        let (ufw_in_sync, ufw_json) = match &ufw_state {
            ufw::State::Inactive => (true, json!({"active": false, "ipv6": false, "live": []})),
            ufw::State::Active { ipv6, all } => {
                let desired = ufw::desired_records(&stored.rules, &self.comment_prefix, *ipv6);
                let owned: Vec<&ufw::Record> = all
                    .iter()
                    .filter(|r| ufw::owned_rule_id(&r.comment, &self.comment_prefix).is_some())
                    .collect();
                let in_sync = owned.len() == desired.len()
                    && desired.iter().all(|w| owned.contains(&w));
                let live_rows: Vec<Value> = owned
                    .iter()
                    .filter_map(|r| {
                        let rule_id = ufw::owned_rule_id(&r.comment, &self.comment_prefix)?;
                        Some(json!({
                            "rule_id": rule_id,
                            "action": r.action,
                            "protocol": r.protocol,
                            "port": r.port,
                            "source": r.source,
                            "family": r.family.as_str(),
                            "comment": r.comment,
                        }))
                    })
                    .collect();
                (
                    in_sync,
                    json!({"active": true, "ipv6": ipv6, "live": live_rows}),
                )
            }
        };
        let described: Vec<policy::LiveRule> = live
            .rules
            .iter()
            .filter_map(|r| policy::describe(&r.chain, &r.comment, &r.exprs))
            .collect();
        Ok(json!({
            "table": self.table,
            "present": live.present,
            "in_sync": nft_in_sync && ufw_in_sync,
            "rules": rules::order(&stored.rules),
            "live": described,
            "ufw": ufw_json,
        }))
    }

    /// At agent start: loads the rules file into the nftables table first (so deny rules are immediately in force even
    /// if UFW has an issue), then reconciles UFW mirrors if UFW is active. Answers `None` when the node has no rules
    /// file, which means the agent has never managed its firewall; then it touches nothing.
    ///
    /// # Errors
    ///
    /// Those of [`Firewall::converge`] or UFW reconciliation.
    pub fn restore(&self) -> Result<Option<bool>, Failure> {
        let _guard = LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(stored) = self.load()? else {
            return Ok(None);
        };
        let nft_changed = self.converge_nft(&stored.rules)?;
        let ufw_state = ufw::inspect(&self.ufw)?;
        let plan = ufw::plan_sync(&ufw_state, &stored.rules, &self.comment_prefix)?;
        let ufw_changed = ufw::apply_plan(&self.ufw, &plan, &self.comment_prefix)?;
        Ok(Some(nft_changed || ufw_changed))
    }

    /// Preflights UFW, converges nftables, then applies UFW mirrors; rolls back nftables on UFW apply failure.
    fn apply_with_rollback(
        &self,
        previous: &[FirewallRule],
        next: &[FirewallRule],
    ) -> Result<bool, Failure> {
        let ufw_state = ufw::inspect(&self.ufw)?;
        let plan = ufw::plan_sync(&ufw_state, next, &self.comment_prefix)?;
        let nft_changed = self.converge_nft(next)?;
        let ufw_changed = match ufw::apply_plan(&self.ufw, &plan, &self.comment_prefix) {
            Ok(changed) => changed,
            Err(err) => {
                let _ = self.converge_nft(previous);
                return Err(err);
            }
        };
        Ok(nft_changed || ufw_changed)
    }

    /// The table the rules render as; `None` when there are no rules.
    fn ruleset(&self, rules: &[FirewallRule]) -> Result<Option<Ruleset>, Failure> {
        if rules.is_empty() {
            return Ok(None);
        }
        let (input, forward) = rules::table_rules(rules);
        policy::render(&self.table, &input, &forward)
            .map(Some)
            .map_err(Failure::from)
    }

    /// Makes the kernel's table and any active UFW mirror match the rules and answers whether it changed anything.
    ///
    /// # Errors
    ///
    /// `firewall.input_invalid`, `firewall.read_failed`, `firewall.apply_failed`, `firewall.verify_failed`, and UFW
    /// inspection/apply/verification failures.
    pub fn converge(&self, rules: &[FirewallRule]) -> Result<bool, Failure> {
        let ufw_state = ufw::inspect(&self.ufw)?;
        let plan = ufw::plan_sync(&ufw_state, rules, &self.comment_prefix)?;
        let nft_changed = self.converge_nft(rules)?;
        let ufw_changed = ufw::apply_plan(&self.ufw, &plan, &self.comment_prefix)?;
        Ok(nft_changed || ufw_changed)
    }

    /// Makes the kernel's nftables table match the rules and answers whether it changed anything. A table that already
    /// matches is left as it is, so its counters stay.
    fn converge_nft(&self, rules: &[FirewallRule]) -> Result<bool, Failure> {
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

    /// The rules file; `None` when it does not exist.
    fn load(&self) -> Result<Option<Stored>, Failure> {
        let path = self.dir.join(RULES_FILE);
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
        let stored: Stored = serde_json::from_slice(&text).map_err(|e| {
            Failure::new("firewall.store_failed", format!("{}: {e}", path.display()))
        })?;
        Ok(Some(stored))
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
