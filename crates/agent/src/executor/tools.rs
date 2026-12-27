//! Supplies role reservations and concrete Process checks to the node's Tool actions.

use std::path::PathBuf;

use orbit_agent_tools::{
    Checks, Node, ToolError, agent_install,
    check::{Checked, Clock, Dependent, Timing, Wait},
    reserved::Reserved,
};
use orbit_proto::ActionError;
use serde_json::Value;

use super::{Context, processes, roles};

struct NodeChecks<'a> {
    ctx: &'a Context,
    clock: Clock,
}

impl Checks for NodeChecks<'_> {
    fn targets(&self, dependents: &[Dependent]) -> Result<Vec<Box<dyn Checked + '_>>, ToolError> {
        processes::dependent_targets(self.ctx, dependents)
            .map_err(|e| ToolError::new("tool.invalid", e.to_string()))
    }

    fn wait(&self) -> &dyn Wait {
        &self.clock
    }

    fn timing(&self) -> Timing {
        Timing::DEFAULT
    }
}

pub fn install_node(ctx: &Context) -> agent_install::Node {
    install_node_for(&ctx.roles, &ctx.agent_unit)
}

/// Where the agent Tool lives on a node with `roles` whose agent runs as `agent_unit`.
pub fn install_node_for(roles: &roles::Settings, agent_unit: &str) -> agent_install::Node {
    agent_install::Node {
        runtime: PathBuf::from(roles.agent_folder()),
        unit: agent_unit.to_owned(),
        state: PathBuf::from(&roles.state),
        swap_unit: format!("{}-agent-install", roles.prefix),
    }
}

pub fn reserved(settings: &roles::Settings) -> Reserved {
    let settings = settings.effective();
    orbit_agent_tools::reserved::reserved(
        orbit_proto::ROLES
            .iter()
            .flat_map(|role| roles::packages(role, &settings)),
    )
}

pub fn run(
    ctx: &Context,
    params: &Value,
    action: impl FnOnce(&Node<'_>, &Value) -> Result<Value, ActionError>,
) -> Result<Value, ActionError> {
    let node = Node {
        prefix: &ctx.roles.prefix,
        checks: &NodeChecks {
            ctx,
            clock: Clock::new(),
        },
        reserved: &|| reserved(&ctx.roles),
        agent: install_node(ctx),
    };
    action(&node, params)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::roles::tests::settings;
    use orbit_agent_tools::reserved::check;
    use orbit_proto::state::{PROTECTED, ROLE_OWNED};

    #[test]
    fn role_packages_are_role_owned_and_the_rest_of_orbit_list_protected() {
        let r = reserved(&settings("orbit"));
        for p in [
            "caddy",
            "docker.io",
            "docker-ce",
            "incus-base",
            "incus-client",
            "git",
            "curl",
        ] {
            assert_eq!(r.get(p), Some(&ROLE_OWNED), "{p}");
        }
        for p in [
            "openssh-server",
            "sudo",
            "ufw",
            "valkey-server",
            "jq",
            "incus",
            "conn-server",
            "wireguard-tools",
        ] {
            assert_eq!(r.get(p), Some(&PROTECTED), "{p}");
        }
        assert!(!r.contains_key("ripgrep"));
        assert_eq!(check(&r, "caddy").unwrap_err().code, ROLE_OWNED);
        assert_eq!(check(&r, "sudo").unwrap_err().code, PROTECTED);
        assert!(check(&r, "ripgrep").is_ok());
    }
}
