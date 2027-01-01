//! What a node needs to measure the managed database servers that run on it, and what it tells of their sizes.
//!
//! The node asks the Hub ([`crate::ask::DATABASE_SERVERS`]), which knows the servers, their databases and the login that Orbit has
//! there. The node keeps the login in memory only. What it measures names everything by the IDs of the Hub's records.

use std::net::Ipv4Addr;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// The NATS subject on which `node` asks. Only its own agent may publish there.
#[must_use]
pub fn subject(prefix: &str, node: &str) -> String {
    format!("{prefix}.agent.{node}.database_servers")
}

/// The servers that run on the node that asks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Servers {
    pub servers: Vec<Server>,
}

/// An active managed database server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Server {
    pub id: i64,
    pub slug: String,
    /// `pgsql`, `mysql` or `redis`.
    pub driver: String,
    /// The node's private address that the server publishes on.
    pub address: Ipv4Addr,
    pub port: u16,
    /// The password of Orbit's own login there, sealed to the node ([`crate::seal`]).
    pub sealed_password: String,
    pub databases: Vec<Database>,
}

/// A database on a [`Server`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Database {
    pub id: i64,
    /// What the server calls it.
    pub name: String,
}

/// How large a database is on the disk of its server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Size {
    pub bytes: u64,
    /// When the server said so.
    pub observed_at: DateTime<Utc>,
}
