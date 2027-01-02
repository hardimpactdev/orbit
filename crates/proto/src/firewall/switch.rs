//! How a node tells what became of a switch of its access ([`super::exposure::Access`]) or of its mode ([`Retirement`]).
//!
//! The Hub orders a switch with a snapshot of its own number, and names the order in it ([`super::Apply::switch`]). The node
//! keeps on disk what became of that one order, whatever else changes its firewall later. So a Hub that lost the answer, or
//! restarted, learns it from the node's report and never has to send the order again.

use serde::{Deserialize, Serialize};

use super::Applied;
use super::exposure::Access;

/// The member of a failed switch's details that says the node refused the order before it began ([`Progress`] has nothing
/// of it then): its firewall is as it was, and the order never runs again.
pub const NOT_STARTED: &str = "switch_not_started";

/// The last switch the node began, and how far it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Progress {
    /// The order that asked for it.
    pub order: String,
    /// The snapshot it brought.
    pub candidate: Applied,
    /// The access that snapshot gives.
    pub access: Access,
    pub phase: Phase,
    /// Why it was not kept, without any secret. A pending one has it when the node could not put its table back yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<Failure>,
}

/// The last retirement of `ufw` the node began, and how far it is. A pending one says nothing about how it ends: the node
/// then still names the snapshot and the mode from before, whatever its kernel holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Retirement {
    /// The order that asked for it.
    pub order: String,
    /// The snapshot that the node enforces once it kept this.
    pub candidate: Applied,
    pub phase: Phase,
    /// Why it was not kept, without any secret. A pending one has it while the node cannot go back: with
    /// `firewall.ufw_restore_failed`, `ufw` does not start again and the candidate stays loaded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<Failure>,
}

/// How far a switch or a retirement is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// The node began it, and has yet to keep it or to put the confirmed table back.
    Pending,
    /// The Hub confirmed the table, and the node saved it.
    Confirmed,
    /// The confirmed table from before is back, or was never replaced.
    Reverted,
    /// One a later agent names. It settles nothing.
    #[serde(other)]
    Unknown,
}

/// Why a node did not keep a switch or a retirement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failure {
    pub code: String,
    /// For a person to read. It never holds a secret.
    pub reason: String,
}
