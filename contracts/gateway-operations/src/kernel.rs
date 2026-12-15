//! Kernel state shared by agent reports, Node snapshots and maintenance receipts.

use serde::{Deserialize, Serialize};

/// Linux kernel observation. Null means unknown. The OS reboot flag is independent.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct KernelObservation {
    /// Release of the running Linux kernel.
    pub running_release: Option<String>,
    /// Release of the newest applicable, fully installed kernel image.
    pub installed_release: Option<String>,
    /// Ubuntu package version of that installed image.
    pub installed_version: Option<String>,
    /// True if Ubuntu offers a newer security image than the installed package, false if a
    /// check found none, or null if the evidence is insufficient.
    pub security_update_available: Option<bool>,
    /// Target image package version when a newer security update is available, otherwise null.
    pub security_update_version: Option<String>,
    /// UTC time of the local observation (RFC 3339).
    #[cfg_attr(feature = "schema", schemars(extend("format" = "date-time")))]
    pub observed_at: Option<String>,
    /// UTC time of the security check (RFC 3339). This can differ from observed_at.
    #[cfg_attr(feature = "schema", schemars(extend("format" = "date-time")))]
    pub security_checked_at: Option<String>,
}

impl KernelObservation {
    /// The observed facts without sampling times, for comparisons and state digests.
    pub fn facts(&self) -> impl Serialize + Eq + '_ {
        (
            &self.running_release,
            &self.installed_release,
            &self.installed_version,
            self.security_update_available,
            &self.security_update_version,
        )
    }
}
