//! Input to the agent's Linux OS maintenance action.

use serde::{Deserialize, Serialize};

/// Packages owned by the Tool update phase, which the OS upgrade must leave alone.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AptUpgrade {
    pub managed_packages: Vec<String>,
}
