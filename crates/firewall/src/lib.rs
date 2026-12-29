//! The node's firewall: Orbit's host policy and operator rules (allow and deny by port, protocol and source) in one
//! `inet` nftables table that the agent owns whole.
//!
//! - [`rules`]: a rule's identity, its checks, and Orbit's order on the node (narrower sources first).
//! - [`policy`]: the matches each rule renders as, the default-drop host floor and Docker DNAT guardrails on pure
//!   Orbit nodes, coexistence mode for shared hosts, and the read-back of a live rule.
//! - [`policy::observe`]: the second table, which only records who reached what over `WireGuard`.
//! - [`nft`], [`nl`], [`kernel`]: the one atomic netlink batch that replaces the table, and the dumps that read it
//!   back. No `nft` CLI runs.
//! - [`store`]: the rules file that survives a reboot, and the whole actions the agent runs (`allow`, `deny`, `remove`,
//!   `list`, `sync`, and the restore at agent start before connecting to NATS).
//! - [`conntrack`], [`verdict`]: the connections that a change takes the access from, which the kernel would let go on.
//! - [`ufw_shim`]: the single isolated coexistence shim for shared hosts where an external active `ufw` owns host
//!   policy.

pub mod conntrack;
pub mod format;
#[cfg(target_os = "linux")]
pub mod kernel;
pub mod netread;
pub mod nft;
pub mod nl;
pub mod policy;
pub mod rules;
pub mod store;
pub mod ufw_shim;
pub mod verdict;

/// Why a firewall action failed: a stable code, and a detail for the agent's log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// The stable code, such as `firewall.rule_conflict`.
    pub code: &'static str,
    /// What went wrong, such as the kernel's errno. It never holds a secret: no firewall input is secret.
    pub detail: String,
}

impl Failure {
    /// A failure with a detail.
    pub fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }
}

impl From<&'static str> for Failure {
    fn from(code: &'static str) -> Self {
        Self {
            code,
            detail: String::new(),
        }
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.detail.is_empty() {
            f.write_str(self.code)
        } else {
            write!(f, "{}: {}", self.code, self.detail)
        }
    }
}

impl std::error::Error for Failure {}
