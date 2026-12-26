//! What `orbit-bus inspect` shows.

use serde::{Deserialize, Serialize};

/// The state of a bus server. Ids and digests are lowercase hexadecimal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    /// The server's id.
    pub bus_id: String,
    /// The directory it decides with.
    pub directory: Option<DirectoryReport>,
    /// The connected Hub's session.
    pub hub_session_id: Option<String>,
    /// Every connection.
    pub connections: Vec<Connection>,
    /// The nodes that count as online, the grace time included.
    pub nodes_online: Vec<String>,
    /// Open streams that last, control streams excluded. A call or a log counts at both of its ends.
    pub streams: u32,
    /// Open subscriptions, presence watches included.
    pub subscriptions: u32,
    /// Subjects that are served.
    pub services: u32,
    /// What was refused or dropped since the start.
    pub counters: Counters,
}

/// The directory in a [`Report`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectoryReport {
    /// Its version.
    pub version: u64,
    /// Its digest.
    pub sha256: String,
    /// How many principals it names.
    pub principals: u32,
}

/// One connection in a [`Report`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Connection {
    /// Its id.
    pub connection_id: String,
    /// The client's session.
    pub session_id: String,
    /// Who it is, such as `node:mini`.
    pub principal: String,
    /// The client's address.
    pub remote: String,
    /// Since when, in Unix seconds.
    pub connected_at: i64,
}

/// Counts since the server's start.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counters {
    /// Messages that reached a subscriber's queue.
    pub delivered: u64,
    /// Messages a subscriber was too slow for.
    pub missed: u64,
    /// Requests refused by a limit.
    pub quota_refused: u64,
    /// Requests and messages refused by the directory's rights.
    pub forbidden: u64,
    /// Connections not let in.
    pub refused_connections: u64,
    /// Connections ended by a revocation.
    pub revoked_connections: u64,
}
