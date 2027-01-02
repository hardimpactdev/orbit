//! What the Hub reads and orders to retire a shared host's `ufw`: Orbit's own table then decides alone.
//!
//! The Hub reads the rules that are not Orbit's ([`crate::rpc::FirewallUfwPreflight`]) and has somebody accept them. The
//! order names what was accepted by its digest ([`super::Retire`]), and the node refuses it once the rules are others. What
//! became of the order stays on the node ([`super::switch::Retirement`]).

use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::Digest;

/// The most bytes of the encoded [`Preflight`]. A longer one is an error: a list that was cut could not be accepted.
pub const MAX_REPLY_BYTES: usize = 512 * 1024;

/// The longest that a node takes for [`crate::action::FIREWALL_UFW_RETIRE`], its wait for a turn, an earlier attempt that
/// it has to undo first and the way back included. The agent checks its own steps against it.
pub const RETIRE_LIMIT: Duration = Duration::from_mins(25);

/// The rules of an active `ufw` that this installation of Orbit did not make.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Preflight {
    /// The lines of `ufw status numbered` without their numbers, in order and all of them. A credential in a comment is
    /// redacted.
    pub rules: Vec<String>,
    /// The SHA-256 of these lines as `ufw` prints them, before the redaction, joined by a line feed.
    pub ufw_rules_sha256: Digest,
}
