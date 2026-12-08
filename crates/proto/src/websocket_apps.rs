//! Websocket registry messages shared by the Gateway and the node's Reverb watcher.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Name of the JetStream KV bucket.
pub fn bucket(prefix: &str) -> String {
    format!("{prefix}_websocket_apps")
}

/// Core NATS subject of an app or the registry refresh marker.
pub fn subject(prefix: &str, key: &str) -> String {
    format!("$KV.{}.{key}", bucket(prefix))
}

/// The Gateway's registry snapshot endpoint for one node.
pub fn snapshot_subject(prefix: &str, node: &str) -> String {
    format!("{prefix}.agent.{node}.websocket_apps")
}

/// The node named by a registry request subject.
pub fn request_node<'a>(prefix: &str, subject: &'a str) -> Option<&'a str> {
    let node = subject
        .strip_prefix(prefix)?
        .strip_prefix(".agent.")?
        .strip_suffix(".websocket_apps")?;
    crate::is_subject_token(node).then_some(node)
}

/// The KV key that tells agents to fetch a new snapshot.
pub const REFRESH: &str = "_refresh";
/// Epoch and revision headers on KV writes, including delete markers.
pub const EPOCH: &str = "Orbit-Registry-Epoch";
pub const REVISION: &str = "Orbit-Registry-Revision";

/// A registered app. This includes its signing secret.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct App {
    pub app_id: String,
    pub key: String,
    pub secret: String,
    pub credential_generation: i64,
}

/// One registry page request, ordered by app ID.
#[derive(Default, Serialize, Deserialize)]
pub struct PageRequest {
    pub after: Option<String>,
}

/// One sealed response page. An agent accepts a snapshot only if every page names the same version.
#[derive(Serialize, Deserialize)]
pub struct Page {
    pub epoch: String,
    pub revision: i64,
    pub apps: Vec<App>,
    pub next: Option<String>,
}

/// A KV value contains one sealed copy per websocket node. A former role holder's old JWT
/// may still let it see the subject, but it no longer gets a box it can open.
pub type SealedApps = BTreeMap<String, String>;

/// The rendered application dotenv lines to apply before a sleeping development Instance serves.
#[derive(Serialize, Deserialize)]
pub struct InstanceEnv {
    pub generation: i64,
    pub application: String,
    pub values: BTreeMap<String, String>,
}
