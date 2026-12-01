//! The `orbit:` rules Orbit intends on a Node: a port of NodeFirewallDesiredRules over NodeFirewallRuleCatalog, in its
//! order: the Instance bridge input, the baseline (public SSH recovery while no active host role closed it, then
//! WireGuard member trust), each active role by name, the CI seed listener, Metrics, then extension contributions.
//!
//! Ported as far as the spike's fixture state reaches. Every branch whose inputs exist but whose PHP source is not ported
//! fails the read (500) instead of answering an incomplete catalog:
//! - the Instance bridge (a Node with `instance_bridge`);
//! - the roles `vpn`, `analytics` and `ci-runner` (its route rule needs the seed listener's ProofSeeds sender), a
//!   `router` with an IPv4 `lan_ip`, and an `ingress` assignment with a Cluster;
//! - Metrics while exactly one active `metrics` role exists;
//! - the AI router guard contribution while `ai_router.node_id` is set.
//!
//! The Gateway role's `orbit:gateway-nats` follows GatewayBus::enabled(); the spike's bus is configured by
//! `SPIKE_NATS_URL`, where PHP reads the engine seed.

use serde_json::{Value, json};

use crate::activity_http::gateway_db;

/// One desired rule: DesiredFirewallRule with its UfwRuleShape flattened. `name` is the comment, as in PHP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DesiredRule {
    pub name: String,
    pub role: Option<String>,
    pub comment: String,
    pub action: String,
    pub direction: String,
    pub source: String,
    pub source_port: String,
    pub destination: String,
    pub port: String,
    pub protocol: String,
    pub interface: Option<String>,
    pub out_interface: Option<String>,
    pub family: Option<String>,
}

impl DesiredRule {
    /// DesiredFirewallRule::toListRow().
    pub(crate) fn list_row(&self) -> Value {
        json!({"name": self.name, "role": self.role, "action": self.action, "source": self.source,
            "destination": self.destination, "port": self.port, "protocol": self.protocol, "interface": self.interface})
    }
}

#[derive(laravel::db::FromRow)]
struct NodeRow {
    wireguard_ip: Option<String>,
    public_ssh_port: Option<i64>,
    instance_bridge: Option<String>,
    lan_ip: Option<String>,
}

#[derive(laravel::db::FromRow)]
struct RoleRow {
    role: String,
    cluster_id: Option<i64>,
}

#[derive(laravel::db::FromRow)]
struct Count {
    n: i64,
}

/// The roles a Node only records (RoleRegistry::recordOnly()); they never close public SSH.
const RECORD_ONLY: &[&str] = &["agent"];
const ROLES: &[&str] = &["gateway", "vpn", "router", "ingress", "app-dev", "app-prod", "metrics", "database", "websocket", "analytics", "ci-runner", "swamp", "agent"];

fn unported(what: &str) -> laravel::Error {
    laravel::abort_with(500, format!("firewall_desired: {what} is not ported to the Rust Gateway"))
}

/// NodeFirewallRuleCatalog::rule(): an allow in on `interface` (or anywhere) to `destination` on a TCP port.
fn rule(comment: &str, port: &str, destination: Option<&str>, interface: Option<&str>, role: Option<&str>) -> DesiredRule {
    let destination = destination.unwrap_or("any");
    DesiredRule {
        name: comment.to_owned(),
        role: role.map(str::to_owned),
        comment: comment.to_owned(),
        action: "allow".into(),
        direction: "in".into(),
        source: "any".into(),
        source_port: "any".into(),
        destination: destination.to_owned(),
        port: port.to_owned(),
        protocol: "tcp".into(),
        interface: interface.map(str::to_owned),
        out_interface: None,
        family: (destination != "any").then(|| "v4".to_owned()),
    }
}

fn wireguard_members(destination: &str) -> DesiredRule {
    DesiredRule {
        name: "orbit:wireguard-members".into(),
        role: None,
        comment: "orbit:wireguard-members".into(),
        action: "allow".into(),
        direction: "in".into(),
        source: "any".into(),
        source_port: "any".into(),
        destination: destination.to_owned(),
        port: "any".into(),
        protocol: "any".into(),
        interface: Some("orbit".into()),
        out_interface: None,
        family: Some("v4".into()),
    }
}

fn bus_enabled() -> bool {
    std::env::var("SPIKE_NATS_URL").is_ok_and(|v| !v.is_empty())
}

/// NodeFirewallDesiredRules::forNode(). A Node that does not exist has no desired rules.
pub(crate) async fn desired_rules(node_id: i64) -> laravel::Result<Vec<DesiredRule>> {
    let Some(node) = gateway_db()?
        .query("select wireguard_ip, public_ssh_port, instance_bridge, lan_ip from nodes where id = ? limit 1")
        .bind(node_id)
        .select_one_as::<NodeRow>()
        .await?
    else {
        return Ok(Vec::new());
    };
    let mut rows = Vec::new();

    if node.instance_bridge.is_some() {
        return Err(unported("the Instance bridge input (InstanceHostIntent)"));
    }

    // NodeFirewallRuleCatalog::wireguardIp(): a missing or empty address throws, which forNode() catches per section.
    let wireguard = node.wireguard_ip.clone().filter(|ip| !ip.is_empty());
    let roles = gateway_db()?
        .query("select role, cluster_id from node_roles where node_id = ? and status = 'active' order by role")
        .bind(node_id)
        .select_as::<RoleRow>()
        .await?;
    if let Some(unknown) = roles.iter().find(|r| !ROLES.contains(&r.role.as_str())) {
        // PHP's RoleName cast throws on an unknown value.
        return Err(laravel::abort_with(500, format!("unknown role [{}]", unknown.role)));
    }

    if let Some(destination) = wireguard.as_deref() {
        // activeRoleClosesPublicSsh(): any active host role (record-only roles excluded).
        if !roles.iter().any(|r| !RECORD_ONLY.contains(&r.role.as_str())) {
            // public_ssh_port is cast with (string); a null port is the empty string.
            let port = node.public_ssh_port.map(|p| p.to_string()).unwrap_or_default();
            rows.push(rule("orbit:public-ssh-recovery", &port, None, None, None));
        }
        rows.push(wireguard_members(destination));
    }

    for assignment in &roles {
        // forNode() skips a role whose rules need a WireGuard address the Node lacks.
        rows.extend(for_role(&node, assignment)?.unwrap_or_default());
    }

    // NativeMetricsFirewallExpectationProvider: no rules unless exactly one active metrics role on an active Node.
    let metrics = gateway_db()?
        .query(
            "select count(*) as n from (select 1 from node_roles r join nodes n on n.id = r.node_id
               where r.role = 'metrics' and r.status = 'active' and n.status = 'active' limit 2)",
        )
        .select_one_as::<Count>()
        .await?
        .map_or(0, |c| c.n);
    if metrics == 1 {
        return Err(unported("the Metrics rules (MetricsExporterProjection)"));
    }

    // AiRouterTaskGuardFirewall: no rules while the guard names no Node.
    let ai_router = gateway_db()?
        .query("select count(*) as n from settings where scope_type = 'gateway' and scope_id = 0 and key = 'ai_router.node_id' and value is not null")
        .select_one_as::<Count>()
        .await?
        .map_or(0, |c| c.n);
    if ai_router > 0 {
        return Err(unported("the AI router guard contribution"));
    }

    Ok(rows)
}

/// NodeFirewallRuleCatalog::forRole(): the role's rules, or None where PHP's wireguardIp() throws.
fn for_role(node: &NodeRow, assignment: &RoleRow) -> laravel::Result<Option<Vec<DesiredRule>>> {
    let role = assignment.role.as_str();
    let wireguard = node.wireguard_ip.as_deref().filter(|ip| !ip.is_empty());
    Ok(Some(match role {
        "gateway" => {
            let mut rules = vec![rule("orbit:gateway-https", "443", Some("any"), Some("orbit"), Some(role))];
            if bus_enabled() {
                rules.push(rule("orbit:gateway-nats", "4222", Some("any"), Some("orbit"), Some(role)));
            }
            rules
        }
        "app-dev" | "app-prod" | "metrics" | "database" | "websocket" | "swamp" | "agent" => Vec::new(),
        "router" => {
            if node.lan_ip.as_deref().is_some_and(|ip| ip.parse::<std::net::Ipv4Addr>().is_ok()) {
                return Err(unported("the router LAN ingress rules (RouterLanIngressPolicy)"));
            }
            Vec::new()
        }
        "ingress" => {
            // ingressPublicHttp(): no rules without a Cluster on the assignment.
            if assignment.cluster_id.is_some() {
                return Err(unported("the ingress public HTTP rules (PublicRouteEligibility)"));
            }
            Vec::new()
        }
        "analytics" if wireguard.is_none() => return Ok(None),
        "vpn" | "analytics" | "ci-runner" => return Err(unported(&format!("the `{role}` role's rules"))),
        other => return Err(laravel::abort_with(500, format!("unknown role [{other}]"))),
    }))
}

/// One protected entry of FirewallProtectedPorts::entries(): a port Orbit keeps open, and the source it is open to
/// (empty for a managed deny).
#[allow(dead_code, reason = "for firewall.deny's protected-port guard, which its owner wires in")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProtectedEntry {
    pub port: String,
    pub source: String,
}

/// The managed part of FirewallProtectedPorts::entries(): the desired rules (desired_rules), then every role assignment's
/// rules whatever its status (NodeFirewallRuleCatalog::ownedByRole: an ingress owns 80 and 443 whether or not its
/// condition holds), as `{port, source}` without `any` ports. The caller adds the fixed entries: 22, the public SSH port
/// and the VPN port, open to any source.
#[allow(dead_code, reason = "for firewall.deny's protected-port guard, which its owner wires in")]
pub(crate) async fn protected_entries(node_id: i64) -> laravel::Result<Vec<ProtectedEntry>> {
    let mut shapes = desired_rules(node_id).await?;
    if let Some(node) = gateway_db()?
        .query("select wireguard_ip, public_ssh_port, instance_bridge, lan_ip from nodes where id = ? limit 1")
        .bind(node_id)
        .select_one_as::<NodeRow>()
        .await?
    {
        let roles = gateway_db()?.query("select role, cluster_id from node_roles where node_id = ? order by id").bind(node_id).select_as::<RoleRow>().await?;
        for assignment in &roles {
            if assignment.role == "ingress" {
                shapes.push(rule("orbit:ingress-http", "80", None, None, Some("ingress")));
                shapes.push(rule("orbit:ingress-https", "443", None, None, Some("ingress")));
                continue;
            }
            // ownedByRole() does not catch wireguardIp(): PHP's read fails there.
            let Some(rules) = for_role(&node, assignment)? else {
                return Err(laravel::abort_with(500, format!("Node [{node_id}] has no WireGuard address for a scoped firewall rule.")));
            };
            shapes.extend(rules);
        }
    }
    Ok(shapes
        .into_iter()
        .filter(|s| s.port != "any")
        .map(|s| ProtectedEntry { source: if s.action == "allow" { s.source } else { String::new() }, port: s.port })
        .collect())
}
