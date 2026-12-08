//! An authenticated node's Core NATS request for an Instance's GitHub credentials.

use serde::{Deserialize, Serialize};

/// Marks a credential request on the node's existing, publish-scoped Gateway relay subject.
pub const REQUEST_HEADER: &str = "Orbit-GitHub-Credentials";
/// The version of the credential request and reply.
pub const VERSION: &str = "1";

/// A repository credential request. The node identity comes from the NATS subject.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    /// The Instance identified by the host agent.
    pub instance_id: u64,
    /// Git's requested path, used only to reject a repository outside the Instance's scope.
    /// The gh wrapper has no path and uses the Instance's Project repository.
    pub repository_path: Option<String>,
}

/// The scoped credential or a failure safe to send to the caller.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reply {
    /// The installation token encrypted to the authenticated node's seal key.
    SealedToken(String),
    /// The Instance or requested repository is outside the caller's scope.
    Denied,
    /// The credential could not be issued.
    Unavailable,
}

/// Whether the installation token fits Git's line protocol and can be passed intact to gh.
pub fn valid_token(token: &str) -> bool {
    (1..=1024).contains(&token.len())
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}
