//! Typed bootstrap data for a restricted development seed clone.

use serde::{Deserialize, Serialize};

/// A file installed under the agent user's home before workspace setup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentHomeFile {
    /// A path relative to the agent user's home.
    pub path: String,
    /// The UTF-8 bytes to install.
    pub content: String,
    /// Whether the agent user can run the file.
    pub executable: bool,
}
