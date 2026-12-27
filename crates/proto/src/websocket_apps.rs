//! Websocket registry messages shared by the Hub and the node's Reverb watcher.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// A registered app. This includes its signing secret.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct App {
    pub app_id: String,
    pub key: String,
    pub secret: String,
    pub credential_generation: i64,
}

/// Every app of the websocket server. A newer revision replaces the one before.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registry {
    pub revision: i64,
    pub apps: Vec<App>,
}

/// The rendered application dotenv lines to apply before a sleeping development Instance serves.
#[derive(Serialize, Deserialize)]
pub struct InstanceEnv {
    pub generation: i64,
    pub application: String,
    pub values: BTreeMap<String, String>,
}
