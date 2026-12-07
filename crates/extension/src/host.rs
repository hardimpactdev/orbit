//! What the Gateway's core offers an extension: reads of its records and the Operations of its own families.
//!
//! An extension builds on core families through [`Host`] and never repeats their rules. A create or destroy here is the
//! same call as the family's API request: the Gateway checks it with the same rules, answers with the same refusals and
//! starts the same Operation. The Gateway registers its host in the application container, so an extension's route takes
//! it as `Inject<dyn Host>` and its MCP tools receive it with their arguments.

use std::fmt;

use futures::future::BoxFuture;
use serde_json::Value;

use crate::Refusal;

/// What a host call returns: the answer, or the family's refusal.
pub type HostResult<T> = Result<T, Refusal>;

/// A secret value, such as a database password. Its `Debug` output never shows it.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    /// Wraps a secret value.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The secret value, for the one place that must send it.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret([REDACTED])")
    }
}

/// A node as an extension sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeFacts {
    /// The node's name.
    pub name: String,
    /// `linux`, or `macos` or `ipados` for an operator device.
    pub platform: String,
    /// Whether the node sent a heartbeat recently.
    pub online: bool,
    /// The node's private IPv4 address, when its host is one.
    pub private_address: Option<String>,
    /// The roles that are active on the node.
    pub roles: Vec<String>,
}

impl NodeFacts {
    /// Whether the node holds this role, active.
    pub fn has_role(&self, role: &str) -> bool {
        self.roles.iter().any(|r| r == role)
    }
}

/// A database connection (a database on a database server) with what a client needs to reach it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseConnection {
    /// The connection's slug.
    pub slug: String,
    /// The driver, such as `pgsql` or `redis`.
    pub driver: String,
    /// `pending`, `active`, `removing` or `failed`.
    pub status: String,
    /// The node that runs the server.
    pub node: String,
    /// The address the server publishes on, once it runs.
    pub host: Option<String>,
    /// The server's port.
    pub port: u16,
    /// The login.
    pub username: String,
    /// The login's password.
    pub password: Secret,
}

/// A Process as an extension sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessFacts {
    /// The Process id.
    pub id: i64,
    /// The node that runs it.
    pub node: String,
    /// Its name, unique for its owner.
    pub name: String,
    /// `creating`, `active` or `failed`.
    pub status: String,
}

/// A Route as an extension sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteFacts {
    /// The Route id.
    pub id: i64,
    /// The domain it serves.
    pub domain: String,
    /// The node whose Caddy serves it.
    pub node: String,
    /// The URL a custom proxy forwards to.
    pub upstream: Option<String>,
    /// `pending`, `active`, `removing` or `failed`.
    pub status: String,
}

/// A firewall rule as an extension sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirewallRuleFacts {
    /// The rule id.
    pub id: i64,
    /// The node it applies on.
    pub node: String,
    /// `allow` or `deny`.
    pub action: String,
    /// One port or a range `first:last`.
    pub port: String,
    /// `tcp`, `udp` or `any`.
    pub protocol: String,
    /// `any`, an address or a CIDR.
    pub source: String,
    /// The rule's state, such as `active`.
    pub status: String,
}

/// An Operation as an extension sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct OperationFacts {
    /// The Operation id.
    pub id: String,
    /// Its kind, such as `process.create`.
    pub kind: String,
    /// The node it runs on.
    pub node: String,
    /// What it was started with, secrets left out.
    pub input: Value,
    /// `running`, `succeeded`, `failed` or `cancelled`.
    pub status: String,
    /// What it returned once it succeeded.
    pub result: Option<Value>,
    /// Why it failed.
    pub error: Option<String>,
}

impl OperationFacts {
    /// Whether the Operation has ended.
    pub fn finished(&self) -> bool {
        self.status != "running"
    }

    /// Whether the Operation ended well.
    pub fn succeeded(&self) -> bool {
        self.status == "succeeded"
    }
}

/// The Gateway's core, as extensions use it. Every create and destroy is the family's own API request.
pub trait Host: Send + Sync {
    /// The domain every private Route ends in, such as `orbit`.
    fn domain_suffix(&self) -> String;

    /// The node with this name.
    fn node<'a>(&'a self, name: &'a str) -> BoxFuture<'a, HostResult<Option<NodeFacts>>>;

    /// The database connection with this slug.
    fn database_connection<'a>(
        &'a self,
        slug: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<DatabaseConnection>>>;

    /// The node's own Process with this name.
    fn process<'a>(
        &'a self,
        node: &'a str,
        name: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<ProcessFacts>>>;

    /// `process:create` with this body (`POST /processes`).
    fn process_create(&self, body: Value) -> BoxFuture<'_, HostResult<OperationFacts>>;

    /// `process:destroy` for a node's own Process (`DELETE /processes/{process}`).
    fn process_destroy(&self, id: i64) -> BoxFuture<'_, HostResult<OperationFacts>>;

    /// The Route that serves this domain.
    fn route<'a>(&'a self, domain: &'a str) -> BoxFuture<'a, HostResult<Option<RouteFacts>>>;

    /// `route:create` with this body (`POST /routes`).
    fn route_create(&self, body: Value) -> BoxFuture<'_, HostResult<OperationFacts>>;

    /// `route:destroy` (`DELETE /routes/{route}`).
    fn route_destroy(&self, id: i64) -> BoxFuture<'_, HostResult<OperationFacts>>;

    /// The node's firewall rule with this id.
    fn firewall_rule<'a>(
        &'a self,
        node: &'a str,
        id: i64,
    ) -> BoxFuture<'a, HostResult<Option<FirewallRuleFacts>>>;

    /// `firewall-rule:create` on the node with this body (`POST /nodes/{node}/firewall-rules`). An allow that Orbit's
    /// own access already gives succeeds at once with `rule_id: null` in its result.
    fn firewall_rule_create<'a>(
        &'a self,
        node: &'a str,
        body: Value,
    ) -> BoxFuture<'a, HostResult<OperationFacts>>;

    /// `firewall-rule:destroy` (`DELETE /nodes/{node}/firewall-rules/{firewall_rule}`).
    fn firewall_rule_destroy<'a>(
        &'a self,
        node: &'a str,
        id: i64,
    ) -> BoxFuture<'a, HostResult<OperationFacts>>;

    /// The Operation with this id.
    fn operation<'a>(&'a self, id: &'a str) -> BoxFuture<'a, HostResult<Option<OperationFacts>>>;

    /// The enabled extensions that depend on the one with this slug, such as `tasks` for `ai-router`.
    fn enabled_dependents<'a>(&'a self, slug: &'a str) -> BoxFuture<'a, HostResult<Vec<String>>>;
}
