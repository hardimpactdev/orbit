//! `firewall.*`: Orbit's operator rules in the node's own nftables table (crate `orbit-firewall`).
//!
//! The table is `<prefix>_firewall` in the `inet` family, with `-` in the name prefix written as `_`: `orbit_firewall`,
//! or `orbit_omega_firewall` on a node shared with the running Orbit. The rules file is in
//! `/var/lib/<prefix>/agent/firewall`. The agent touches no other table.

use orbit_firewall::kernel::NodeNetfilter;
use orbit_firewall::rules::Verdict;
use orbit_firewall::store::Firewall;
use serde_json::Value;

use super::Context;

/// The `inet` table the agent owns for this name prefix.
pub fn table(prefix: &str) -> String {
    format!("{}_firewall", prefix.replace('-', "_"))
}

fn firewall(ctx: &Context) -> Firewall<NodeNetfilter> {
    Firewall {
        netfilter: NodeNetfilter,
        table: table(&ctx.roles.prefix),
        dir: format!("{}/firewall", ctx.roles.state).into(),
    }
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

/// At agent start: loads the node's rules file into the table again, since nftables forgets its tables at reboot.
/// A node without a rules file is left as it is.
pub fn restore(ctx: &Context) {
    match firewall(ctx).restore() {
        Ok(None) => {}
        Ok(Some(changed)) => tracing::info!(changed, "firewall rules restored"),
        Err(err) => tracing::error!(%err, "firewall restore failed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_follows_the_name_prefix() {
        assert_eq!(table("orbit"), "orbit_firewall");
        assert_eq!(table("orbit-omega"), "orbit_omega_firewall");
        assert!(orbit_firewall::policy::table_name(&table(&"a-".repeat(13))));
    }
}
