/// Inputs are observations from the Gateway's locked admission snapshot and stock validators.
/// They are separate from submitted request fields and do not establish host capability.
#[allow(
    dead_code,
    reason = "candidate admission stays private until fleet qualification"
)]
pub(super) enum Scope<'a> {
    SshAccessConverge {
        node: i64,
        digest: Option<&'a str>,
        pinned_active_linux: bool,
        managed_account: &'a str,
        recorded_key_count: usize,
    },
    RoleRelocate {
        confirmed: bool,
        role: &'a str,
        source: i64,
        target: i64,
        prior_source: Option<i64>,
        same_cluster_dedicated: bool,
        pinned_active_nodes: bool,
        transition_clear: bool,
    },
    AgentRekey {
        node: i64,
        attempt: i64,
        active_managed_linux: bool,
        pinned: bool,
        independent_executor: bool,
    },
    Converge {
        managed_linux: bool,
        manual: bool,
        scope: &'a str,
        agent_pin_valid: bool,
        cli_pin_valid: bool,
        has_role_tool_or_network_effects: bool,
        captured_digests: &'a [(&'a str, &'a str); 5],
        full: bool,
    },
    Remove {
        force: bool,
        offline: bool,
        host_pinned: bool,
        role_count: usize,
        guards_pass: bool,
        sole_active_hub_owns_dns: bool,
        other_publisher_delta: bool,
    },
    RouterSet {
        active_linux_member: bool,
        admission_clear: bool,
        no_old_assignment: bool,
        route_count: usize,
        has_tld: bool,
        has_dns_delta: bool,
        lan_tuple_count: usize,
        packages_qualified: bool,
    },
}

impl Scope<'_> {
    pub(super) fn kind(&self) -> &'static str {
        match self {
            Self::SshAccessConverge { .. } => "node.ssh_access_converge",
            Self::RoleRelocate { .. } => "node.role_relocate",
            Self::AgentRekey { .. } => "node.agent_rekey",
            Self::Converge { .. } => "node.converge",
            Self::Remove { .. } => "node.remove",
            Self::RouterSet { .. } => "cluster.router_set",
        }
    }

    pub(super) fn matches_chart(&self) -> bool {
        match *self {
            Self::SshAccessConverge {
                node,
                digest: Some(_),
                pinned_active_linux: true,
                managed_account,
                recorded_key_count: 1,
            } => node > 0 && !managed_account.is_empty() && managed_account != "root",
            Self::RoleRelocate {
                confirmed: true,
                role: "ingress",
                source,
                target,
                prior_source,
                same_cluster_dedicated: true,
                pinned_active_nodes: true,
                transition_clear: true,
            } => {
                source > 0
                    && target > 0
                    && source != target
                    && prior_source.unwrap_or(source) == source
            }
            Self::AgentRekey {
                node,
                attempt,
                active_managed_linux: true,
                pinned: true,
                independent_executor: true,
            } => node > 0 && attempt > 0,
            Self::Converge {
                managed_linux: true,
                manual: true,
                scope: "base",
                agent_pin_valid: true,
                cli_pin_valid: true,
                has_role_tool_or_network_effects: false,
                captured_digests,
                full: false,
            } => captured_digests.iter().all(|(current, saved)| {
                current == saved
                    && current.len() == 64
                    && current
                        .bytes()
                        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            }),
            Self::Remove {
                force: true,
                offline: true,
                host_pinned: false,
                role_count: 0,
                guards_pass: true,
                sole_active_hub_owns_dns: true,
                other_publisher_delta: false,
            }
            | Self::RouterSet {
                active_linux_member: true,
                admission_clear: true,
                no_old_assignment: true,
                route_count: 0,
                has_tld: false,
                has_dns_delta: false,
                lan_tuple_count: 0,
                packages_qualified: true,
            } => true,
            _ => false,
        }
    }
}
