//! `firewall.*`: Orbit's operator rules in the node's own nftables table (crate `orbit-firewall`), plus UFW
//! allow-rule mirroring when UFW is active on the node.
//!
//! The table is `<prefix>_firewall` in the `inet` family, with `-` in the name prefix written as `_`: `orbit_firewall`,
//! or `orbit_omega_firewall` on a node shared with the running Orbit. Mirrored UFW allow rules carry the marker
//! `<prefix>:rule-<id>` (`orbit:rule-<id>` or `orbit-omega:rule-<id>`). The rules file is in
//! `/var/lib/<prefix>/agent/firewall`. The agent touches no other table and no UFW rule without that marker.

use orbit_firewall::kernel::NodeNetfilter;
use orbit_firewall::rules::Verdict;
use orbit_firewall::store::Firewall;
use orbit_firewall::ufw::NodeUfw;
use serde_json::Value;

use super::Context;

/// The `inet` table the agent owns for this name prefix.
pub fn table(prefix: &str) -> String {
    format!("{}_firewall", prefix.replace('-', "_"))
}

/// The UFW comment marker prefix the agent owns for this name prefix (`orbit:rule-` or `orbit-omega:rule-`).
pub fn ufw_comment_prefix(prefix: &str) -> String {
    format!("{prefix}:rule-")
}

fn firewall_for(prefix: &str, state_dir: &str) -> Firewall<NodeNetfilter, NodeUfw> {
    Firewall {
        netfilter: NodeNetfilter,
        ufw: NodeUfw,
        table: table(prefix),
        comment_prefix: ufw_comment_prefix(prefix),
        dir: format!("{state_dir}/firewall").into(),
    }
}

fn firewall(ctx: &Context) -> Firewall<NodeNetfilter, NodeUfw> {
    firewall_for(&ctx.roles.prefix, &ctx.roles.state)
}

/// `firewall.allow`.
pub fn allow(ctx: &Context, params: &Value) -> Result<Value, String> {
    firewall(ctx)
        .ensure(Verdict::Allow, params)
        .map_err(|e| e.to_string())
}

/// `firewall.deny`.
pub fn deny(ctx: &Context, params: &Value) -> Result<Value, String> {
    firewall(ctx)
        .ensure(Verdict::Deny, params)
        .map_err(|e| e.to_string())
}

/// `firewall.remove`.
pub fn remove(ctx: &Context, params: &Value) -> Result<Value, String> {
    firewall(ctx).remove(params).map_err(|e| e.to_string())
}

/// `firewall.list`.
pub fn list(ctx: &Context, _params: &Value) -> Result<Value, String> {
    firewall(ctx).list().map_err(|e| e.to_string())
}

/// At agent start, before anything that needs the network: loads the node's rules file into the table again, since
/// nftables forgets its tables at reboot, and reconciles UFW mirrors if UFW is active. A node without a rules file is
/// left as it is.
pub fn restore(prefix: &str, state_dir: &str) {
    match firewall_for(prefix, state_dir).restore() {
        Ok(None) => {}
        Ok(Some(changed)) => tracing::info!(changed, "firewall rules restored"),
        Err(err) => tracing::error!(%err, "firewall restore failed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_and_ufw_marker_follow_the_name_prefix() {
        assert_eq!(table("orbit"), "orbit_firewall");
        assert_eq!(table("orbit-omega"), "orbit_omega_firewall");
        assert!(orbit_firewall::policy::table_name(&table(&"a-".repeat(13))));
        assert_eq!(ufw_comment_prefix("orbit"), "orbit:rule-");
        assert_eq!(ufw_comment_prefix("orbit-omega"), "orbit-omega:rule-");
        assert!(orbit_firewall::ufw::valid_comment_prefix(
            &ufw_comment_prefix("orbit-omega")
        ));
    }
}
