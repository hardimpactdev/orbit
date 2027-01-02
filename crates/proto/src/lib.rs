//! Message types and NATS subjects shared by the Orbit Hub and agent.

#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::dbg_macro,
        clippy::todo,
        clippy::undocumented_unsafe_blocks,
        clippy::panic_in_result_fn
    )
)]

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

mod action_codes;
mod action_error;
pub use action_codes::{ACTION_CODES, ACTION_STEPS, is_action_code, is_action_step};
pub use action_error::{ACTION_FAILED, ActionError};
pub mod ingress;

pub mod advisories;
pub mod apt_repository;
pub mod ask;
pub mod bulk;
pub mod bus_role;
pub mod cluster;
pub mod conn;
pub mod create_failure;
pub mod dashboard;
pub mod database_servers;
pub mod dependencies;
mod development_mail;
pub mod docker;
#[cfg(feature = "egress")]
pub mod egress;
pub use development_mail::{DevelopmentMail, MAILPIT_SMTP_PORT, MAILPIT_UI, MailTarget};
pub mod conn_server;
pub mod firewall;
pub mod github_credentials;
pub mod health_check;
pub mod host_link;
pub mod hub_switch;
pub mod hub_url;
pub mod identity;
pub mod instance;
pub mod instance_check;
pub mod instance_exec;
pub mod instance_inventory;
pub mod instance_publish;
pub mod ios_delivery;
pub mod jetstream;
pub mod kv;
pub mod lan_route;
pub mod macos_app_install;
pub mod macos_signing;
pub mod maintenance;
pub mod managed;
pub mod metrics;
pub mod nats;
pub mod nested_fleet;
pub mod node_key;
pub mod object;
pub mod packages;
pub mod phases;
pub mod pki;
pub mod process_states;
pub mod production;
pub mod provider_cli;
pub mod provider_template;
pub mod remote_control;
pub mod replica;
pub mod role_settings;
pub mod rpc;
pub mod runtimes;
pub mod scaleset;
pub mod seal;
pub mod server_binary;
pub mod state;
pub mod storage;
pub mod task_insights;
pub mod tool_pins;
pub mod version;
pub mod vm_link;
pub mod websocket_apps;
/// The Mac's device relay, shared with Conn.
pub use orbit_hub_operations::device_relay;

pub use health_check::{DEFAULT_HEALTH_SECONDS, HealthCheck, HealthCheckError, MAX_HEALTH_SECONDS};
pub use role_settings::{RoleSettingError, RoleSettings};

/// The NATS subject prefix when `ORBIT_SUBJECT_PREFIX` is unset. The Hub and every agent
/// must use the same prefix.
pub const DEFAULT_SUBJECT_PREFIX: &str = "orbit";

/// The component a release manifest names Orbit Agent's builds by (`agent-<platform>` entries). The Hub admits and the
/// agent installs a pin from a manifest only under this name.
pub const AGENT_COMPONENT: &str = "agent";

/// Whether `token` can stand as one NATS subject token (a node name or the subject prefix).
pub fn is_subject_token(token: &str) -> bool {
    !token.is_empty()
        && !token
            .chars()
            .any(|c| matches!(c, '.' | '*' | '>') || c.is_whitespace() || c.is_control())
}

/// Whether `path` is a canonical absolute path a Process may name inside an Instance (a working
/// directory, an environment file, a mount): `/`, or `/` and segments other than empty, `.` and
/// `..`, so no trailing slash or `//`; at most 4096 bytes and no control character. The Hub
/// admits and the agent renders by this one rule.
pub fn is_canonical_path(path: &str) -> bool {
    path == "/"
        || path.strip_prefix('/').is_some_and(|rest| {
            path.len() <= 4096
                && !path.bytes().any(|byte| byte.is_ascii_control())
                && rest
                    .split('/')
                    .all(|segment| !matches!(segment, "" | "." | ".."))
        })
}

/// The workspace folder of an Instance container: its checkout and every file an Instance
/// Process may read its environment from.
pub const INSTANCE_WORKSPACE: &str = "/srv/workspace";

/// Whether `path` may be an Instance Process's `environment_file`: a canonical path
/// ([`is_canonical_path`]) inside [`INSTANCE_WORKSPACE`]. systemd reads `EnvironmentFile=` as
/// root before it drops to the unit's user, so a file outside the workspace could hand the
/// Process root-only secrets. A node Process takes no environment file. The Hub admits and
/// the agent renders by this one rule (Orbit's `ContainerProcesses::assertWorkspacePath`).
#[must_use]
pub fn is_workspace_file(path: &str) -> bool {
    is_canonical_path(path)
        && path
            .strip_prefix(INSTANCE_WORKSPACE)
            .is_some_and(|rest| rest.len() > 1 && rest.starts_with('/'))
}

/// Whether `branch` is a Git branch name (`git check-ref-format --branch` rules, at most 255
/// bytes) that cannot read as an option or leave `refs/heads`. Shared by the Hub and the
/// agent so neither accepts a branch name the other refuses (ported from Orbit's
/// `apps/agent/crates/instance/src/fetch.rs` and `orbit-git`).
#[must_use]
pub fn is_valid_branch(branch: &str) -> bool {
    !branch.is_empty()
        && branch.len() <= 255
        && branch != "HEAD"
        && branch != "@"
        && !branch.starts_with(['-', '/', '.'])
        && !branch.ends_with(['/', '.'])
        && !branch.contains("..")
        && !branch.contains("//")
        && !branch.contains("@{")
        && !branch
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7f || b"~^:?*[\\".contains(&b))
        && branch.split('/').all(|part| {
            !part.is_empty()
                && !part.starts_with('.')
                && !(part.len() >= 5
                    && part.as_bytes()[part.len() - 5..].eq_ignore_ascii_case(b".lock"))
        })
}

/// The name prefix when `ORBIT_NAME_PREFIX` is unset.
pub const DEFAULT_NAME_PREFIX: &str = "orbit";

/// Whether `prefix` can prefix every name the Hub and agent make from it: Linux user names
/// (`<prefix>-caddy` stays within 32 characters), unit names, folders and Docker names.
pub fn is_name_prefix(prefix: &str) -> bool {
    (1..=26).contains(&prefix.len())
        && prefix.starts_with(|c: char| c.is_ascii_lowercase())
        && prefix
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// Whether `name` is a Process name: 1 to 63 lowercase letters, digits or inner hyphens.
pub fn is_process_name(name: &str) -> bool {
    let lower = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    (1..=63).contains(&name.len())
        && name.bytes().next().is_some_and(lower)
        && name.bytes().last().is_some_and(lower)
        && name.bytes().all(|b| lower(b) || b == b'-')
}

/// Whether `user` can be a node's login user (`node.setup`): a Linux user name other than root.
pub fn is_login_user(user: &str) -> bool {
    user != "root"
        && (1..=32).contains(&user.len())
        && user.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
        && user
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

/// How often the agent puts its heartbeat into the presence bucket ([`kv::presence_subject`]).
pub const HEARTBEAT_INTERVAL_SECS: u64 = 5;

/// Roles a node can hold.
/// The agent carries out `dns.converge` ([`action::DNS_CONVERGE`]): the Hub publishes private DNS to it on its own,
/// outside `vpn.converge`.
pub const DNS_CONVERGE_CAPABILITY: &str = "dns.converge";

/// The agent carries out `macos.app_sign` (advertised dynamically when a valid root-owned
/// `apple-signing.toml` is present on a macOS node).
pub use macos_signing::MACOS_APP_SIGN_CAPABILITY;

/// The agent carries out `macos.app_install` (advertised dynamically when a valid root-owned
/// `app-install.toml` or verified self-signature Team ID is present on a macOS node).
pub use macos_signing::MACOS_APP_INSTALL_CAPABILITY;

/// The agent carries out Team-ID trust-anchor `macos.app_install` orders for custom targets
/// (advertised dynamically when a valid root-owned `app-install.toml` sets
/// `allow_team_signed_apps = true`).
pub use macos_signing::MACOS_APP_INSTALL_TEAM_ANCHOR_CAPABILITY;

/// The agent populates `NodeState.tools["orbit"]` with a live on-disk `/Applications` scan of
/// Orbit-managed `.app` bundles so the Hub can detect on-disk deletion drift safely.
pub use macos_signing::MACOS_APP_INSTALL_DRIFT_SCAN_CAPABILITY;

/// The agent carries out `macos.ios_delivery` (advertised dynamically when a valid root-owned
/// `ios-delivery.toml` is present on a macOS node).
pub use ios_delivery::{IOS_DELIVERY_BULK_INPUT_CAPABILITY, MACOS_IOS_DELIVERY_CAPABILITY};

/// Policy-gated macOS node capabilities advertised dynamically in [`state::NodeState`] only by
/// nodes whose local root-owned policy files enable them.
pub const NODE_CAPABILITIES: &[&str] = &[
    MACOS_APP_SIGN_CAPABILITY,
    MACOS_APP_INSTALL_CAPABILITY,
    MACOS_APP_INSTALL_TEAM_ANCHOR_CAPABILITY,
    MACOS_APP_INSTALL_DRIFT_SCAN_CAPABILITY,
    MACOS_IOS_DELIVERY_CAPABILITY,
    IOS_DELIVERY_BULK_INPUT_CAPABILITY,
];

/// The macOS agent carries out `devices.converge` ([`action::DEVICES_CONVERGE`]). An agent that implements it adds this to
/// its [`state::NodeState::extra_capabilities`]; the Hub sends the order to no other.
pub const DEVICES_CONVERGE_CAPABILITY: &str = "devices.converge";

/// The agent carries out `remote_control_terminal.converge` ([`action::REMOTE_CONTROL_TERMINAL_CONVERGE`]). An agent that
/// implements it adds this to its [`state::NodeState::extra_capabilities`]; the Hub sends the order to no other.
pub const REMOTE_CONTROL_TERMINAL_CONVERGE_CAPABILITY: &str = "remote_control_terminal.converge";

/// The agent reads the names orders give the Hub, Conn, Conn Server and the Agent themselves since the rename: the
/// `conn_server` pin of `node.converge`, and the `hub` guest of a nested fleet. This Hub sends those names to every agent.
/// The agent still announces this for a Hub of an earlier release, which sends the former names to one that does not.
pub const PRESENT_NAMES_CAPABILITY: &str = "names.present";

/// The agent pins the Hub's public key an order carries ([`bulk::HUB_KEY_PARAM`]) and reports the pinned one
/// ([`state::AgentState::hub_public_key`]). It tells an agent that has pinned none yet from one that cannot.
pub const HUB_KEY_PIN_CAPABILITY: &str = "hub_key.pin";

/// The agent keeps the Hub's HTTP origin an order carries ([`hub_url::PARAM`]) and reports the one it keeps
/// ([`state::AgentState::hub_url`]). An agent that implements it adds this to its [`state::NodeState::extra_capabilities`];
/// the Hub sends the origin to no other. It is not in [`CAPABILITIES`]: each agent announces it of its own accord.
pub const HUB_URL_CAPABILITY: &str = "hub.url";

/// The agent serves, reads and uploads artifacts over the bulk lane ([`action::BULK_OFFER`], [`action::BULK_FETCH`],
/// [`action::BULK_RELEASE`] and orders of [`bulk::Carrier::Bulk`]). A macOS agent exchanges artifacts with the Hub's store
/// alone, so it takes only the last of these. The agent needs the Hub's public key too, which it reports once it pinned it
/// ([`HUB_KEY_PIN_CAPABILITY`]): the capability alone does not make a node ready.
pub const BULK_LANE_CAPABILITY: &str = "bulk.lane";

/// The agent keeps its firewall from the Hub's numbered snapshots ([`action::FIREWALL_APPLY`]) and reports the one it
/// applied ([`firewall::FirewallState::applied`]). It refuses the orders that changed one rule at a time.
pub const FIREWALL_SNAPSHOT_CAPABILITY: &str = "firewall.snapshot";

/// The agent renders named source sets, exposures and strict access from a firewall snapshot
/// ([`firewall::exposure::Access`]). An agent without it refuses a snapshot with a member it does not know, so the Hub
/// sends it none of these.
pub const FIREWALL_STRICT_CAPABILITY: &str = "firewall.strict";

/// The agent reports the access of its confirmed firewall and what became of the last switch of it
/// ([`firewall::Report::access`], [`firewall::switch`]), and takes an order that names one ([`firewall::Apply::switch`]). The
/// Hub switches no other node.
pub const FIREWALL_ACCESS_CAPABILITY: &str = "firewall.access";

/// The agent reads the rules in `ufw` that are not Orbit's ([`rpc::FirewallUfwPreflight`]), retires a shared host's `ufw`
/// ([`action::FIREWALL_UFW_RETIRE`]) and reports its mode and what became of that ([`firewall::Report::retirement`]). The
/// Hub sends neither to an agent without it. Only a Linux agent has the handlers, and adds this to its
/// [`state::NodeState::extra_capabilities`]; every agent reports [`CAPABILITIES`].
pub const FIREWALL_UFW_RETIRE_CAPABILITY: &str = "firewall.ufw_retire";

/// The agent takes the addresses its peers reach it at from a firewall snapshot ([`firewall::Snapshot::peer_addresses`]),
/// serves its artifacts on these alone, and opens grants to them. It keeps the grants of a split worker release until the
/// Hub settles them ([`production::SplitCutoverPhase::SettleGrants`]). The Hub sends neither to an agent without it.
pub const FIREWALL_GRANTS_CAPABILITY: &str = "firewall.grants";

/// The agent runs a docker Process with the `command` its order carries, in place of the image's `CMD`. An older agent
/// would drop the member, or read a confined order that has one as a systemd unit, so the Hub sends it no such order.
pub const PROCESS_DOCKER_COMMAND_CAPABILITY: &str = "process.docker_command";

/// The agent has a docker Process's image check its files before a container with them takes the place of another
/// ([`docker::DockerStartup::check_command`]). An older agent would drop the member and replace the container unchecked, so the
/// Hub sends it no such order.
pub const PROCESS_STARTUP_CHECK_CAPABILITY: &str = "process.startup_check";

/// What this agent build can do beyond its roles, reported beside its node state ([`state::KnownRoles`]). The Hub
/// gates newer orders on these, never on a version.
pub const CAPABILITIES: &[&str] = &[
    DNS_CONVERGE_CAPABILITY,
    PRESENT_NAMES_CAPABILITY,
    HUB_KEY_PIN_CAPABILITY,
    BULK_LANE_CAPABILITY,
    FIREWALL_SNAPSHOT_CAPABILITY,
    FIREWALL_STRICT_CAPABILITY,
    FIREWALL_ACCESS_CAPABILITY,
    FIREWALL_GRANTS_CAPABILITY,
    PROCESS_DOCKER_COMMAND_CAPABILITY,
    PROCESS_STARTUP_CHECK_CAPABILITY,
];

/// The role of the Hub's own node.
pub const HUB_ROLE: &str = "hub";

/// The name [`HUB_ROLE`] had before. Both names mean the one role: a Hub or an agent of either release accepts both
/// until every fleet has moved to [`HUB_ROLE`], and a node holds the role under one of them.
pub const LEGACY_HUB_ROLE: &str = "gateway";

/// The role of the node that runs the fleet's message bus (`orbit-bus`).
pub const BUS_ROLE: &str = "bus";

pub const ROLES: &[&str] = &[
    HUB_ROLE,
    LEGACY_HUB_ROLE,
    "app-dev",
    "app-prod",
    "database",
    "websocket",
    "mail-dev",
    "vpn",
    "dns",
    "ingress",
    "nats",
    BUS_ROLE,
];

/// Whether `role` is one of [`ROLES`].
pub fn is_role(role: &str) -> bool {
    ROLES.contains(&role)
}

/// Whether `role` is the Hub's role, under either of its names.
#[must_use]
pub fn is_hub_role(role: &str) -> bool {
    other_hub_role_name(role).is_some()
}

/// The other name of the Hub's role, when `role` is one of the two ([`HUB_ROLE`], [`LEGACY_HUB_ROLE`]).
#[must_use]
pub fn other_hub_role_name(role: &str) -> Option<&'static str> {
    match role {
        HUB_ROLE => Some(LEGACY_HUB_ROLE),
        LEGACY_HUB_ROLE => Some(HUB_ROLE),
        _ => None,
    }
}

/// The one name `role` is owned under: [`HUB_ROLE`] for the Hub's role under either name, else `role` itself. Compare
/// singleton owners by it. It is also the role's public name, in every API request, answer and message; a record and an
/// order keep the name the role is recorded under.
#[must_use]
pub fn ownership_name(role: &str) -> &str {
    if is_hub_role(role) { HUB_ROLE } else { role }
}

/// Unordered role pairs that cannot share a node, ported from Orbit's `RoleRegistry`. The two names of the Hub's role
/// are such a pair too: a node holds it under one name.
pub const ROLE_CONFLICT_PAIRS: &[(&str, &str)] = &[
    (HUB_ROLE, LEGACY_HUB_ROLE),
    ("hub", "app-dev"),
    ("hub", "app-prod"),
    ("hub", "database"),
    ("hub", "ingress"),
    (LEGACY_HUB_ROLE, "app-dev"),
    (LEGACY_HUB_ROLE, "app-prod"),
    (LEGACY_HUB_ROLE, "database"),
    (LEGACY_HUB_ROLE, "ingress"),
    ("vpn", "database"),
    ("ingress", "app-dev"),
    ("ingress", "database"),
    ("app-dev", "app-prod"),
];

/// Whether `first` and `second` cannot share a node (symmetric; a role never conflicts with itself).
#[must_use]
pub fn roles_conflict(first: &str, second: &str) -> bool {
    first != second
        && ROLE_CONFLICT_PAIRS
            .iter()
            .any(|&(a, b)| (a == first && b == second) || (a == second && b == first))
}

/// Roles that at most one node in the fleet may hold, ported from the PHP Orbit's `RoleRegistry`
/// (`singleton: true`). `ingress` is per-Cluster in the PHP Orbit rather than fleet-wide; Orbit has no
/// Clusters yet. `nats` owns the fleet's one NATS/JetStream broker and `bus` the
/// one message bus (`orbit-bus`) beside it. `dns` owns the fleet's one private DNS
/// server (`orbit-dns`), which sits next to the `vpn` hub. `mail-dev` runs the fleet's one Mailpit, where every
/// development Instance's mail goes. The Hub's role is one singleton under both of its names.
pub const SINGLETON_ROLES: &[&str] = &[
    HUB_ROLE,
    LEGACY_HUB_ROLE,
    "vpn",
    "dns",
    "websocket",
    "mail-dev",
    "nats",
    BUS_ROLE,
];

/// Whether `role` is a fleet-wide singleton role.
#[must_use]
pub fn is_singleton_role(role: &str) -> bool {
    SINGLETON_ROLES.contains(&role)
}

/// Roles protected from generic add/remove/relocate after enrollment, ported from Orbit's
/// `RoleRegistry` (`mutable: false`). `vpn` and `nats` are assigned during `node:add` enrollment; only the
/// dedicated broker adoption and relocation flow may move `nats`. `dns` comes with `vpn` at enrollment and
/// stays on the `vpn` owner.
pub const IMMUTABLE_ROLES: &[&str] = &["vpn", "dns", "nats"];

/// Whether `role` is a known role that may be added or removed after enrollment via generic role
/// endpoints.
#[must_use]
pub fn is_mutable_role(role: &str) -> bool {
    is_role(role) && !IMMUTABLE_ROLES.contains(&role)
}

/// The waits of a production release's `instance.release_environment` on the agent. The Hub budgets the action
/// above [`release_limits::environment_worst_case`].
pub mod release_limits {
    use std::time::Duration;

    /// The wait for the Instance's release lock.
    pub const LOCK: Duration = Duration::from_secs(60);
    /// `php artisan config:cache` in the live release.
    pub const CONFIG_CACHE: Duration = Duration::from_secs(120);
    /// The web server's reload.
    pub const WEB_RELOAD: Duration = Duration::from_secs(60);
    /// One Process unit's `systemctl is-active`.
    pub const UNIT_CHECK: Duration = Duration::from_secs(30);
    /// One Process unit's restart.
    pub const UNIT_RESTART: Duration = Duration::from_secs(120);

    /// The longest an environment refresh that restarts `units` Processes waits on its commands.
    #[must_use]
    pub fn environment_worst_case(units: usize) -> Duration {
        let units = u32::try_from(units).unwrap_or(u32::MAX);
        LOCK + CONFIG_CACHE + WEB_RELOAD + (UNIT_CHECK + UNIT_RESTART).saturating_mul(units)
    }
}

/// The limits of every step list: a Project's setup, teardown and dev deploy steps and a production Instance's deploy
/// steps. The Hub refuses a list past them; the agent refuses an order past them and holds one run of a list to the
/// total.
pub mod step_limits {
    /// The longest one step runs, in seconds.
    pub const MAX_TIMEOUT_SECONDS: u64 = 900;
    /// The longest a whole list runs, in seconds: the sum of its steps' timeouts.
    pub const MAX_TOTAL_SECONDS: u64 = 3600;
    /// The most steps a list holds.
    pub const MAX_STEPS: usize = 32;
    /// The most workspace paths a setup step tracks.
    pub const MAX_SETUP_INPUTS: usize = 32;
    /// The setup input path length limit in bytes.
    pub const MAX_SETUP_INPUT_BYTES: usize = 1024;
    /// The most workspace paths a dev deploy step tracks.
    pub const MAX_DEV_DEPLOY_INPUTS: usize = 16;
    /// The dev deploy input path length limit in bytes.
    pub const MAX_DEV_DEPLOY_INPUT_BYTES: usize = 255;

    /// Validates a workspace-relative Git path and removes one optional trailing slash.
    #[must_use]
    pub fn normalize_input(path: &str, max_bytes: usize) -> Option<&str> {
        if path.len() > max_bytes || path.bytes().any(|b| b.is_ascii_control()) {
            return None;
        }
        let path = path.strip_suffix('/').unwrap_or(path);
        if path.split('/').any(|part| matches!(part, "" | "." | "..")) {
            return None;
        }
        Some(path)
    }

    #[cfg(test)]
    mod tests {
        use super::{MAX_DEV_DEPLOY_INPUT_BYTES, normalize_input};

        #[test]
        fn a_single_trailing_slash_is_normalized() {
            assert_eq!(
                normalize_input("apps/web/", MAX_DEV_DEPLOY_INPUT_BYTES),
                Some("apps/web")
            );
            for invalid in [
                "/",
                "/apps/web",
                "apps//web",
                "apps/web//",
                "apps/../web",
                "apps/./web",
                "apps/\nweb",
            ] {
                assert_eq!(
                    normalize_input(invalid, MAX_DEV_DEPLOY_INPUT_BYTES),
                    None,
                    "{invalid:?}"
                );
            }
            assert_eq!(normalize_input("apps/web/", 8), None);
        }
    }
}

/// Action kinds the Hub sends to an agent.
/// The limits every wait of a database action stays within on the agent. The Hub budgets each
/// database action above the sum of the waits on its longest path.
pub mod database_limits {
    use std::time::Duration;

    /// One SQL login, TLS and authentication included.
    pub const CONNECT: Duration = Duration::from_secs(10);
    /// One admin statement: PostgreSQL's `statement_timeout`, MySQL's `lock_wait_timeout` and
    /// `innodb_lock_wait_timeout`.
    pub const ADMIN_STATEMENT: Duration = Duration::from_secs(30);
    /// One statement of a caller's `database.read` or `database.write`.
    pub const SQL_STATEMENT: Duration = Duration::from_secs(25);
    /// One Docker container removal, its stop timeout included.
    pub const CONTAINER_REMOVE: Duration = Duration::from_secs(60);
    /// One other Docker command: an inspect or a restart.
    pub const CONTAINER_COMMAND: Duration = Duration::from_secs(30);
    /// A restarted server's wait to answer its protocol.
    pub const SERVER_READY: Duration = Duration::from_secs(120);
    /// One Valkey socket read or write.
    pub const VALKEY_IO: Duration = Duration::from_secs(5);
    /// An import's hard limit from the load's start, its rollback and recount included.
    pub const IMPORT_LOAD: Duration = Duration::from_secs(3600);
    /// The longest a database server transfer's archive, upload, download or restore of one data volume may take.
    pub const SERVER_TRANSFER: Duration = Duration::from_secs(3600);
    /// The largest data volume archive a database server transfer moves.
    pub const SERVER_TRANSFER_BYTES: u64 = 64 << 30;
}

/// How long ingress waits for public HTTPS and DNS cache expiry before it gives up.
pub const INGRESS_CUTOVER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60 * 60);

pub mod action {
    /// Answers with the hostname and uptimes.
    pub const PING: &str = "ping";
    /// Params `{"role": ...}`. Applies a role to the node.
    pub const ROLE_ADD: &str = "role.add";
    /// Params `{"role": ...}`. Takes a role off the node.
    pub const ROLE_REMOVE: &str = "role.remove";
    /// The node leaves the fleet: the agent answers, then stops and disables its own systemd unit.
    pub const NODE_REMOVE: &str = "node.remove";
    /// Params `{"login_user", "public_key", "harden_ssh"}`. Sent once after node:add's first heartbeat: the agent
    /// finishes the node's setup, such as closing root SSH login once the login user can still log in by that key.
    pub const NODE_SETUP: &str = "node.setup";
    /// Params `{"roles": [...], "full": bool}`. Converges each named role (`node.role_converge`), in
    /// order, skipping a role whose state is in sync unless `full`. Answers each role's outcome
    /// and the node's fresh state digest. [`crate::firewall::confirm::RETRY_PARAM`] comes with an operator's converge.
    pub const NODE_CONVERGE: &str = "node.converge";
    /// Read-only VMPal inspection, refresh and fenced cleanup. See [`crate::provider_template`].
    pub const PROVIDER_TEMPLATE_INSPECT: &str = "provider_template.inspect";
    pub const PROVIDER_TEMPLATE_REFRESH: &str = "provider_template.refresh";
    pub const PROVIDER_TEMPLATE_RECONCILE: &str = "provider_template.reconcile";
    /// Params [`crate::conn::Message`]. The machine's own Conn Server has one provider CLI send one short real message
    /// through the AI Router. Answers `{}` once the model replied.
    pub const CONN_MESSAGE: &str = "conn.message";
    pub const NODE_APT_UPGRADE: &str = "node.apt_upgrade";
    /// Params `{"pki": {root, intermediate, key}}`. The node's new intermediate CA under the same Fleet Root CA, before
    /// the old one runs out: the agent records it, writes it into Caddy's storage and has Caddy read it again. Nothing
    /// else on the node changes.
    pub const PKI_RENEW: &str = "pki.renew";
    /// Params `{"sites": [{"id", "domain", "publication", "upstream" | "release", "instance_id"?, "wake"?}], "keep":
    /// [route ids]}`: every Route the node's Caddy serves; the Routes in `keep` (another running Operation changes them)
    /// stay as the node serves them. The node changes its Caddy through the admin socket and keeps each sleeping
    /// Instance's swapped upstream and each production Instance's live release. A development Route goes whole to the
    /// container's FrankenPHP, which proxies `/__orbit/vite` to the dev server itself.
    pub const ROUTE_CADDY_CONVERGE: &str = "route.caddy_converge";
    /// Installs and converges the node's native metrics exporter.
    pub const METRICS_EXPORTER_CONVERGE: &str = "metrics.exporter_converge";
    /// Removes the node's Orbit-managed native metrics configuration.
    pub const METRICS_EXPORTER_REMOVE: &str = "metrics.exporter_remove";
    /// Installs and converges the native cAdvisor of a node without Docker ([`super::metrics::CadvisorConverge`]).
    pub const METRICS_CADVISOR_CONVERGE: &str = "metrics.cadvisor_converge";
    /// Removes the native cAdvisor, if the node has one.
    pub const METRICS_CADVISOR_REMOVE: &str = "metrics.cadvisor_remove";
    /// Applies just the metrics-only Caddy listener when the scraper changes.
    pub const METRICS_CADDY_CONFIGURE: &str = "metrics.caddy_configure";
    pub const ROUTE_CADDY_CHANGE: &str = "route.caddy_change";
    pub const ROUTE_CADDY_SWITCH: &str = "route.caddy_switch";
    pub const ROUTE_INGRESS_WATCH: &str = "route.ingress_watch";
    /// Purges cached Varnish objects for one Route domain on an ingress node.
    pub const ROUTE_CACHE_PURGE: &str = "route.cache_purge";
    /// Installs managed Caddy on a candidate and applies its sealed Fleet PKI.
    pub const CLUSTER_ROUTER_PREPARE: &str = "cluster.router_prepare";
    /// Applies Cluster routing and source rules to managed Caddy.
    pub const CLUSTER_CADDY_CONFIGURE: &str = "cluster.caddy_configure";
    /// Checks the candidate's and the members' HTTPS listeners under the Fleet Root CA.
    pub const CLUSTER_ROUTER_PROBE: &str = "cluster.router_probe";
    /// Params `{"driver", "slug", "tag", "port", "address", "password", ...}`. Runs a managed PostgreSQL, MySQL or Valkey server. One that
    /// runs is left as it is, unless its addresses change.
    pub const DATABASE_SERVER_CREATE: &str = "database_server.create";
    /// Params: [`DATABASE_SERVER_CREATE`]'s. A person restarts the server: its container is made anew on the same volume, with the command
    /// that servers have now. Answers as [`DATABASE_SERVER_CREATE`] and `{"restarted": true}`, which only a new container has. It is no
    /// option of the create: an older agent would leave that out, and answer that all is well.
    pub const DATABASE_SERVER_RESTART: &str = "database_server.restart";
    /// Params `{"driver", "slug", ...}`. Creates a database and its owner (SQL) or ACL user (Valkey).
    pub const DATABASE_CREATE: &str = "database.create";
    /// Params `{"driver", "address", "port", "root_password", "database", "username", "password"}`.
    /// Verifies the owner and privileges of an existing SQL database and proves its login.
    pub const DATABASE_REGISTER: &str = "database.register";
    /// Params `{"driver", "address", "port", "root_password", "owner", "databases"}`.
    /// Resets one or more databases in a connection's recorded test pool so they are clean for the next test run.
    pub const DATABASE_TEST_CLEAN: &str = "database.test_clean";
    /// Params `{"driver", "database", "users", ...}`. Drops a database and its logins (SQL) or ACL user (Valkey).
    pub const DATABASE_DESTROY: &str = "database.destroy";
    /// Params `{"driver", "database", "owner", "username", "password", "read_only", "replication"}`.
    pub const DATABASE_USER_CREATE: &str = "database_user.create";
    /// Params `{"driver", "slug"}`. Removes the server container; its data volume stays.
    pub const DATABASE_SERVER_DESTROY: &str = "database_server.destroy";
    /// Params [`super::bulk::Offer`]. Lets the ticket's destination read the artifact this node staged from this node's
    /// bulk port, until the ticket expires or [`BULK_RELEASE`]. Answers `{artifact}`.
    pub const BULK_OFFER: &str = "bulk.offer";
    /// Params [`super::bulk::Fetch`]. Reads the ticket's artifact from the node that offers it, resuming where a broken
    /// connection stopped, and holds it for the order that uses it. A failed fetch leaves nothing. Answers `{bytes}`.
    pub const BULK_FETCH: &str = "bulk.fetch";
    /// Params [`super::bulk::Release`]. Drops what this node staged or received under the name, whole or not.
    pub const BULK_RELEASE: &str = "bulk.release";
    /// Params `{"driver", "slug", "transfer", "bucket"}`. Takes the server off the node's active servers file, stops its
    /// container (the cold write boundary for every engine) and writes the archive of the stopped data volume
    /// `<prefix>-<slug>-data` into this node's out-bucket `bucket` as object `transfer`, or, with `"carrier": "bulk"` in
    /// place of `bucket`, stages it for [`BULK_OFFER`]. The container and the volume stay. Answers
    /// `{transfer, sha256, bytes}`, and `"carrier": "bulk"` for a staged one. With `"peer_path": false` a new export is
    /// refused (`bulk.no_path`) before the server stops ([`super::bulk::PEER_PATH`]).
    pub const DATABASE_SERVER_TRANSFER_EXPORT: &str = "database_server.transfer_export";
    /// Params: [`DATABASE_SERVER_CREATE`]'s and `{"transfer", "sha256", "bytes"}`. Refuses when the node already holds
    /// the server's container or volume (`database.server_transfer_destination_exists`), reads object `transfer`
    /// through the Hub's object relay, or with `{"carrier": "bulk", "ticket"}` what [`BULK_FETCH`] brought, checks its SHA-256 and size (`database.server_transfer_archive_mismatch`),
    /// restores the data volume and runs the server as [`DATABASE_SERVER_CREATE`] does: started, admin login and
    /// version verified, recorded active. A failed import removes what it made. Answers as [`DATABASE_SERVER_CREATE`].
    pub const DATABASE_SERVER_TRANSFER_IMPORT: &str = "database_server.transfer_import";
    /// Params `{"driver", "slug"}`. Removes the server's container by its inspected Docker id and its data volume, and
    /// takes it off the node's active servers file: the source after the ownership switch. For a destination's failed
    /// import the params also carry `{"transfer"}`, and the node removes only what that transfer's import made (its
    /// claim or receipt names the transfer); anything else stays and the answer has `"removed": false`.
    pub const DATABASE_SERVER_TRANSFER_RETIRE: &str = "database_server.transfer_retire";
    /// Params: [`DATABASE_SERVER_CREATE`]'s and `{"transfer"}`. Starts the exported source server again on its untouched
    /// volume, verifies its admin login and version, and records it active. Answers as [`DATABASE_SERVER_CREATE`].
    pub const DATABASE_SERVER_TRANSFER_RESTORE: &str = "database_server.transfer_restore";
    /// Params `{"slug", "address", "port", "password"}`. Closes a Valkey server's default user to require its password.
    /// Params `{"import", "driver", "address", "port", "database", "username", "password", "dump": {"bucket", "name",
    /// "size", "sha256"}}`. Loads a PostgreSQL or MySQL dump from the node's in-bucket into an empty database, as its
    /// owner, within [`database_limits::IMPORT_LOAD`](super::database_limits::IMPORT_LOAD). One long order: the agent
    /// keeps it alive with progress acknowledgements and answers the load's result as the receipt.
    pub const DATABASE_IMPORT: &str = "database.import";
    /// Params `{"address", "database", "username", "password", "sql"}`. One statement as the connection's login; answers
    /// `{"row_count", "truncated"}`.
    pub const DATABASE_WRITE: &str = "database.write";
    /// Params `{"listener": {"hostname", "address"}}`. Sets Caddy's private Reverb listener.
    pub const WEBSOCKET_LISTENER: &str = "websocket.listener";
    /// One whole action: the Instance's container (from the Instance image, or a copy of its default's seed `source`),
    /// its branch checked out, its `.env`, the Project's setup steps, its Process units, FrankenPHP and the Processes
    /// started, its Conn Server (`conn`), and for a default its seed `seed-<commit>`. Each phase skips what is already there, so a resent order
    /// continues where an earlier run stopped. Progress names each phase; the answer holds every phase's seconds.
    /// With `mail` (`mailpit`, the default, or `project`), its `mail` phase sets up the container's mail path to the
    /// fleet's Mailpit (`mail_target`, a [`crate::MailTarget`], absent while no node holds `mail-dev`) and, for
    /// `mailpit`, points the stock `.env` mailer line at it.
    pub const INSTANCE_CREATE: &str = "instance.create";
    /// A step of a sealed, point-to-point development seed migration.
    pub const INSTANCE_REPLICA: &str = "instance.replica";
    /// Params `{"instance_id", "application", "mail", "mail_target"?}`. Sets up or repairs one Instance's use of the
    /// fleet's Mailpit: the container's mail proxies are in place and reach it, and with `mail` `mailpit` the stock
    /// `.env` mailer line points at it. Replaces Orbit's `instance.mail_update`.
    pub const INSTANCE_MAILPIT_SETUP: &str = "instance.mailpit_setup";
    /// One whole action on a Project's default: start, fetch and probe; nothing more when the workspace is at the
    /// commit and the seed holds it; else check out, run the setup steps whose inputs changed, converge the Processes,
    /// check, and retake the seed through `next-<commit>`. A failure keeps the old seed.
    pub const INSTANCE_DEPLOY: &str = "instance.deploy";
    /// Params `{"instance_id"}`. Deletes the Instance's container and the node's mirror of its repository.
    /// With `"flavor": "production"`, `instance.create`, `instance.deploy` and `instance.destroy` act on a production
    /// Instance's release containers instead: create makes its shared volume and upstream file; deploy builds a release
    /// in preparation, clones and checks a candidate, switches the Route's upstream to it, checks the public site and
    /// drains the old live; destroy removes every release container, the volume and the node's files.
    pub const INSTANCE_DESTROY: &str = "instance.destroy";
    /// Verify a candidate and run a Project check in a restricted Instance.
    pub const INSTANCE_CHECK: &str = "instance.check";
    /// Params [`crate::instance_exec::Exec`]. Runs one bounded command as `agent` inside a restricted task Instance's
    /// container, at most once, and answers [`crate::instance_exec::Executed`].
    pub const INSTANCE_EXEC: &str = "instance.exec";
    pub const INSTANCE_TASK_EXPORT: &str = "instance.task_export";
    pub const INSTANCE_TASK_VERIFY: &str = "instance.task_verify";
    /// Fast-forward a clean task branch to a proven published head.
    pub const INSTANCE_TASK_SYNC: &str = "instance.task_sync";
    pub const INSTANCE_TASK_MERGE_BASE: &str = "instance.task_merge_base";
    /// A production Instance's retained `old` serves again through the same switch, checks and retire as a deploy.
    pub const INSTANCE_ROLLBACK: &str = "instance.rollback";
    /// Params `{"instance_id"}`. What serves a production Instance (`live`, `old`, address, artifact), checked against
    /// the node's live link and upstream file.
    pub const INSTANCE_RELEASE_READ: &str = "instance.release_read";
    /// Params `{"flavor": "production", "instance_id", "application", "environment", "restart": [{"process_id",
    /// "name"}]}`. A production Instance's `env:sync`: the live release gets the rendered `.env` (a secret), its
    /// configuration cache again when it has one, a web server reload and the restart of the running Processes named.
    /// Answers `{"live", "runtime": "refreshed" | "uncached", "restarted"}`.
    pub const INSTANCE_RELEASE_ENVIRONMENT: &str = "instance.release_environment";
    /// Params `{"instance_id"}`. The node's free memory, swap and release pool, and the memory preparation and live hold,
    /// for the Hub's capacity check before a production deploy.
    pub const INSTANCE_CAPACITY_READ: &str = "instance.capacity_read";
    /// Params `{"instance_id"}`. A development Instance's workspace branch, commit and whether it is dirty, for
    /// `instance:clone`.
    pub const INSTANCE_SOURCE_READ: &str = "instance.source_read";
    /// Params `{"instance_id", "instance_name", "application", "steps"}`. Runs the Project's setup steps in the running
    /// container, every step from the start of the list, and stops at the first failure.
    pub const INSTANCE_SETUP: &str = "instance.setup";
    /// Params `{"project_id", "repository_url", "branch"?, "commit"?, "paths"}`. Fetches the branch into the node's
    /// mirror of the Project's repository and answers each path's mode and text at its head or at the commit.
    pub const PROJECT_SOURCE: &str = "project.source";
    /// Params `{"process_id", "name", "command", "start", ...}`. Renders, verifies and installs
    /// a Process's systemd unit, then starts it or leaves it stopped. Every `process.*` action
    /// takes an optional `instance_id`: the unit is then in that Instance's container.
    pub const PROCESS_CREATE: &str = "process.create";
    /// Params `{"process_id", "name", "runtime": "docker", "image", ...}`. Pulls a docker Process's new image, replaces
    /// its container, checks it, and brings the previous container back when the check fails.
    pub const PROCESS_UPDATE: &str = "process.update";
    /// Params `{"instance_id", "address"?}`. Puts a running development Instance to sleep: its sites' upstream goes to
    /// the agent's `wake.sock` first, then an Incus freeze with memory pushed to swap; a container whose memory does
    /// not fit in swap is stopped instead. The same sleep the agent's idle path runs.
    pub const INSTANCE_SLEEP: &str = "instance.sleep";
    /// Params `{"instance_id", "address"?}`. The sleep of [`INSTANCE_SLEEP`] that only ever freezes, for a task
    /// instance whose agents' Conn threads must survive: a container whose memory does not fit in swap is thawed again
    /// and keeps serving, and the action refuses with `instance.sleep_would_stop` instead of stopping it. A separate
    /// kind, so an agent that does not know it refuses it (`action.unknown`) instead of running the ordinary sleep.
    pub const INSTANCE_SLEEP_FROZEN: &str = "instance.sleep_frozen";
    /// Params `{"instance_id", "web"?, "ready_seconds"?, "address"?, "dev_env"?}`. Wakes a sleeping Instance through
    /// the same local path a visit to `wake.sock` takes: prefetches its swapped memory, unfreezes it (or boots a
    /// container that sleep stopped), writes the container's `instance.env` from `dev_env` (`{"domain"?,
    /// "dev_servers"}`, as [`INSTANCE_DEV_ENV`] takes it) and restarts the running dev servers when the file changed,
    /// waits for its web port, then swaps its sites' upstream back to the container.
    pub const INSTANCE_WAKE: &str = "instance.wake";
    /// Params `{"instance_id", "agent_home_files"}`. The wake of a macOS task VM before a turn: succeeds only once the
    /// guest holds exactly those files ([`crate::instance::AgentHomeFile`], at least one) and runs the host's released
    /// Conn Server, on its own state. A separate kind, so an agent that cannot bring the review tools up to date refuses
    /// it (`node.unsupported_platform`) before it starts the VM, instead of waking it with the tools it slept with.
    pub const INSTANCE_WAKE_TASK: &str = "instance.wake_task";
    /// Params `{"instance_id", "domain"?, "dev_servers": [{"process_id", "name"}]}`. Writes a development container's
    /// `/etc/<prefix>/instance.env` (`APP_URL`, `ORBIT_DEV_SERVER_ORIGIN`) for `domain`; when the file changed and the
    /// container runs, restarts each running dev server named. A sleeping Instance keeps the file for its next wake.
    /// Answers `{changed, restarted}`, or `{pending: true}` for a sleeping Instance.
    pub const INSTANCE_DEV_ENV: &str = "instance.dev_env";
    /// Params `{"instance_id", "application", "lines"}`. The newest lines of the Instance's application log, redacted.
    pub const INSTANCE_LOGS: &str = "instance.logs";
    /// Params `{"instance_id", "transfer"}`. Wakes a sleeping container through the power path, stops it and sends its
    /// export to this node's out-bucket `bucket` as object `transfer`, or, with `"carrier": "bulk"` in place of `bucket`,
    /// stages it for [`BULK_OFFER`] and answers that `carrier` too. With `"peer_path": false` a new export is refused
    /// (`bulk.no_path`) before anything stops ([`super::bulk::PEER_PATH`]). The container stays, stopped, until `instance.destroy` or `instance.transfer_restore`.
    /// With `"flavor": "production"` it drains and stops the single-node live release (its Processes, Schedule timers
    /// and upstream) and exports the live release, `instance-<id>-shared` and the release state as one object of at
    /// most 16 GiB; every source container and the volume stay.
    pub const INSTANCE_TRANSFER_EXPORT: &str = "instance.transfer_export";
    /// Params `{"instance_id", "transfer", "sha256", "bytes"}`. Receives object `transfer`, or with
    /// `{"carrier": "bulk", "ticket"}` takes what [`BULK_FETCH`] brought, checks it, imports the container and starts it. With `"flavor": "production"` it also takes `{commit, artifact,
    /// application, web, routes, health_path, environment, processes, schedules, access}`: imports the shared volume
    /// and the live release, checks the artifact, installs this node's `.env` and units, checks readiness, records the
    /// upstream and starts the work. Answers `{container, address, artifact}`.
    pub const INSTANCE_TRANSFER_IMPORT: &str = "instance.transfer_import";
    /// Publishes an imported Instance's Conn Server after the Hub has revoked its withdrawn sessions.
    pub const INSTANCE_TRANSFER_PUBLISH_CONN: &str = "instance.transfer_publish_conn";
    /// Params `{"instance_id", "transfer"}`. Wakes or starts the exported source container again through the power path
    /// and deletes the object. With `"flavor": "production"` and `{address, application, routes, health_path}` it
    /// starts the source's live release at its recorded address, checks readiness, points the upstream back at it and
    /// restarts the work its export stopped.
    pub const INSTANCE_TRANSFER_RESTORE: &str = "instance.transfer_restore";
    /// Params `{"streams"}`. The whole list of live log streams this node serves; the agent starts and stops streams to
    /// match it and publishes their events on [`super::subject::log_stream`].
    pub const LOG_STREAMS_APPLY: &str = "log.streams_apply";
    /// Params `{"process_id", "name"}`. Starts and enables the Process's unit.
    pub const PROCESS_START: &str = "process.start";
    /// Params `{"process_id", "name"}`. Stops and disables the Process's unit.
    pub const PROCESS_STOP: &str = "process.stop";
    /// Params `{"process_id", "name"}`. Restarts the Process's unit.
    pub const PROCESS_RESTART: &str = "process.restart";
    /// Params `{"process_id", "name"}`. Stops and deletes the Process's unit.
    pub const PROCESS_DESTROY: &str = "process.destroy";
    /// Params `{"instance_id", "processes": [<process.create params>]}`. Installs an Instance's
    /// Processes in its container and removes every other Process unit the container holds.
    pub const PROCESS_INSTALL_INSTANCE_DEFINITIONS: &str = "process.install_instance_definitions";
    /// Params `{"instance_id", "schedule_id", "working_directory", "calendar", "command",
    /// "timeout_seconds", "desired"}`. Writes a Schedule's script, service and timer in the
    /// Instance's container and sets the timer to `desired` (`enabled` or `disabled`).
    pub const SCHEDULE_CREATE: &str = "schedule.create";
    /// Params `{"instance_id", "schedule_id"}`. Enables and starts the Schedule's timer.
    pub const SCHEDULE_ENABLE: &str = "schedule.enable";
    /// Params `{"instance_id", "schedule_id"}`. Stops and disables the Schedule's timer.
    pub const SCHEDULE_DISABLE: &str = "schedule.disable";
    /// Params `{"instance_id", "schedule_id"}`. Starts one run of the Schedule now.
    pub const SCHEDULE_RUN: &str = "schedule.run";
    /// Params `{"instance_id", "schedule_id", "cascade"}`. Disables the timer and deletes the
    /// Schedule's files; without `cascade` it refuses while a run is active.
    pub const SCHEDULE_DESTROY: &str = "schedule.destroy";
    /// Params `{"instance_id", "schedules": [{"schedule_id", "working_directory", "calendar",
    /// "command", "timeout_seconds", "desired"}]}`. Installs a new Instance's Schedules and
    /// removes every other Schedule its container holds.
    pub const SCHEDULE_INSTALL_INSTANCE_DEFINITIONS: &str = "schedule.install_instance_definitions";
    /// Params `{"instance_id", "application", "environment": {"set": [{"key", "value"}], "remove": [{"key",
    /// "fingerprint"}]}, "paths": [{"name", "port", "present"}]}`. Opens or closes the container's paths to the servers of
    /// its attached databases, writes and removes their keys in `.env`, and restarts the running units after a change.
    pub const INSTANCE_CONNECTION_ENVIRONMENT: &str = "instance.connection_environment";
    /// Params `{"instance_id", "application", "set": [{"key", "value"}], "replace"?}`: each value as its `.env` line holds
    /// it after `=`. Writes each key's line into the Instance's `.env` and leaves every other line as it is; a missing
    /// `.env` is made. With `replace` the file holds exactly `set` afterwards. After a change, Laravel's cached configuration goes and the running units restart. Answers
    /// `{"environment": {"status", "written", "added", "kept", "unchanged", "removed"}, "restarted"}`: key names, never a value.
    pub const INSTANCE_SYNC_ENVIRONMENT: &str = "instance.sync_environment";
    /// Params `{"instance_id", "subject", "label", "seal_to"}`. Issues one session of the Instance's Conn Server that
    /// lasts until revoked; a session an earlier run left under `subject` goes first. Answers `{"session_id", "sealed"}`,
    /// `sealed` holding `{"token"}` sealed to `seal_to`.
    pub const CONN_SESSION_ISSUE: &str = "conn.session_issue";
    /// Params `{"environment_id", "subject", "label", "seal_to"}`: no Instance, the target is the host Node's own Conn
    /// Server. Finds the Conn Server installed on the host (its systemd unit or launchd job), refuses one whose state
    /// folder names another `environment_id`, and issues through its CLI, as its account, one session that lasts until
    /// revoked under `subject` (`orbit-held-<32 lowercase hex>`); a session an earlier run left under `subject` goes
    /// first. Answers `{"session_id", "sealed"}`, `sealed` holding `{"token"}` sealed to `seal_to`.
    pub const CONN_HOST_SESSION_ISSUE: &str = "conn.host_session_issue";
    /// Params `{"instance_id", "subjects"}`. Revokes the sessions under the subjects on the Instance's Conn Server through its HTTP API, which
    /// closes their sockets at once. Answers `{"revoked", "absent"}`.
    pub const CONN_SESSION_REVOKE: &str = "conn.session_revoke";
    /// Params `{"instance_id"?, "peer_ip", "scope"?}`. Closes every live Remote Control connection from WireGuard
    /// address `peer_ip` to Instance `instance_id`, or to the host app, the device relay, every Instance and the node's
    /// Terminal when `instance_id` is absent, and refuses that peer's new connections there for
    /// [`crate::remote_control::DROP_REFUSAL_SECS`]. `scope` ([`crate::remote_control::DropPeerScope`]) limits it to
    /// some of these; absent means all. A VM has no Terminal, so an `instance_id` with the scope `terminal` is refused. A
    /// Mac agent that predates `scope` ignores it, and has no Terminal. Conn Server routes and other peers are untouched.
    /// Answers `{"dropped"}`, the number of VM route connections closed.
    ///
    /// A Linux node serves only the Terminal and refuses an `instance_id`. The scope `host` drops nothing there, and
    /// `dropped` counts no Terminal stream, so it is always 0.
    pub const REMOTE_CONTROL_DROP_PEER: &str = "remote_control.drop_peer";
    /// Params [`crate::host_link::DevicesOrder`] `{"settings": {"enabled", "allow_agents"}, "identity"?}`, macOS hosts
    /// only. Applies the device relay's settings without touching Remote Control, and reports the order's digest as
    /// [`crate::state::NodeState::device_settings`]. The Hub sends it only to an agent that reports
    /// [`super::DEVICES_CONVERGE_CAPABILITY`].
    pub const DEVICES_CONVERGE: &str = "devices.converge";
    /// Params [`crate::remote_control::RemoteControlTerminalOrder`] `{"enabled", "login_user"?, "listen_ip"?,
    /// "allowed_peers"}`. Turns the node's Remote Control Terminal on or off, and reports the order's digest as
    /// [`crate::state::NodeState::remote_control_terminal_digest`]. Only for an agent that reports
    /// [`super::REMOTE_CONTROL_TERMINAL_CONVERGE_CAPABILITY`]. Answers `{"status", "digest", "state"}`, with the node's
    /// [`crate::state::NodeState`]: a Linux node's whole, a Mac's without what takes a scan. A Terminal that cannot serve
    /// is a status, not a failure. The order in force again keeps a Rex that answers, with its sessions, and starts one
    /// that ended.
    pub const REMOTE_CONTROL_TERMINAL_CONVERGE: &str = "remote_control_terminal.converge";
    /// Applies the complete, numbered firewall snapshot of a node. Uses [`crate::firewall::Apply`]. The Hub sends it, and
    /// [`crate::firewall::SNAPSHOT_PARAM`] beside other orders, only to an agent that reports
    /// [`super::FIREWALL_SNAPSHOT_CAPABILITY`]. A repeat of the applied snapshot succeeds and touches nothing; a lower
    /// revision, or the same one with other content, is refused.
    pub const FIREWALL_APPLY: &str = "firewall.apply";
    /// Has Orbit's own table decide on a shared host in place of `ufw`, which it switches off and leaves installed. Uses
    /// [`crate::firewall::Retire`]. Only for an agent that reports [`super::FIREWALL_UFW_RETIRE_CAPABILITY`]. The node keeps
    /// it once it reached the Hub with `ufw` on and again with `ufw` off, and otherwise brings `ufw` back before its table
    /// goes. Answers the [`crate::firewall::switch::Retirement`], which `firewall.list` names too, so a lost answer needs no
    /// second order. The same order again answers the same and changes nothing.
    pub const FIREWALL_UFW_RETIRE: &str = "firewall.ufw.retire";
    /// Params `{"manager", "package", "desired_version", "package_owned", "repository", "repository_packages"}`.
    /// Installs a Tool's package; refuses a present package Orbit does not own.
    pub const TOOL_INSTALL: &str = "tool.install";
    /// Params as `tool.install`. Moves an owned Tool to its pin or the manager's candidate.
    pub const TOOL_UPDATE: &str = "tool.update";
    /// Params as `tool.install`, with `repository_packages` the owned members that stay. Removes an owned Tool's package
    /// when the removal plan is that package alone.
    pub const TOOL_REMOVE: &str = "tool.remove";
    /// Params `{"repositories": [{"repository", "packages"}], "tools": [...], "removed_repositories": [...]}`.
    /// Publishes repositories, then makes each registered Tool match; one result per part.
    pub const TOOL_CONVERGE: &str = "tool.converge";
    /// Params `{"repository": {"name", "uris", "suites", "components", "architectures", "signing_key", "auth"},
    /// "packages"}`. Publishes a signed apt repository after verifying its key.
    pub const TOOL_APT_REPOSITORY_ADD: &str = "tool.apt_repository_add";
    /// Params `{"name"}`. Removes an apt repository's source, keyring, preference and login.
    pub const TOOL_APT_REPOSITORY_REMOVE: &str = "tool.apt_repository_remove";
    /// No params. Each Tool Manager's state on the node and whether the agent writes its packages.
    pub const TOOL_MANAGER_LIST: &str = "tool.manager_list";
    /// Params `{"address", "listen_port", "peers": [{"name", "public_key", "address"}], "dns": {"records",
    /// "suffixes", "requesters", "overrides"}}`. On the `vpn` node: makes the WireGuard hub hold exactly these peers
    /// (live, without dropping the others) and serves the private DNS zone on the hub address.
    pub const VPN_CONVERGE: &str = "vpn.converge";
    /// Params `orbit_vpn_zone::Published` `{"listen", "lan"?, "zone"}`. On the `dns` role holder: saves the private
    /// DNS zone for `orbit-dns.service` (or the agent's in-process fallback) on the `WireGuard` address and the
    /// optional LAN address, verifies the answers on every address, and answers its digest. Independent of the `vpn`
    /// role; the Hub sends it only to an agent that reports [`super::DNS_CONVERGE_CAPABILITY`].
    pub const DNS_CONVERGE: &str = "dns.converge";
    /// Params `{"address", "hub": {"public_key", "endpoint", "allowed_ips"}, "dns": {"server", "domains", "check"?} |
    /// null}`. A node's own tunnel to the hub and its split DNS, as a phase of node converge. Makes a new key pair when
    /// the private key is missing and answers only the public key.
    pub const NODE_WIREGUARD_CONVERGE: &str = "node.wireguard_converge";
    /// Params [`super::lan_route::WireGuardLanPeers`] `{"listen_port"?, "lan_peers": [{"name", "public_key",
    /// "endpoint", "allowed_ips"}]}`. On a macOS Cluster member: applies its Cluster LAN WireGuard peers and optional
    /// listen port without touching the hub peer owned by its hand-imported tunnel configuration.
    pub const NODE_WIREGUARD_LAN_PEERS: &str = "node.wireguard_lan_peers";
    /// Params [`super::hub_switch::HubSwitchPrepare`]. Persists an operation-bound staged switch of the node's hub
    /// endpoints with everything a local switch and rollback need, rendered while the old control channel answers:
    /// the prior endpoints and, when the tunnel moves, both WireGuard interface files. Changes no endpoint; with
    /// `wireguard_hub` it stages the destination hub passively. Answers the phase and the node's WireGuard public key.
    pub const HUB_SWITCH_PREPARE: &str = "hub_switch.prepare";
    /// Params [`super::hub_switch::HubSwitchStep`]. Switches to the prepared destination while it is authorized:
    /// persists the switch, then applies the NATS broker, the WireGuard interface, forwarding and the firewall.
    pub const HUB_SWITCH_EXECUTE: &str = "hub_switch.execute";
    /// Params [`super::hub_switch::HubSwitchStep`]. Confirms a switched step before its deadline; it never rolls
    /// back afterwards.
    pub const HUB_SWITCH_CONFIRM: &str = "hub_switch.confirm";
    /// Params [`super::hub_switch::HubSwitchStep`]. Rolls an unconfirmed step back to the prior endpoints locally.
    pub const HUB_SWITCH_ROLLBACK: &str = "hub_switch.rollback";
    /// Params [`super::hub_switch::HubRetirement`]. On the former hub: marks the hub fenced first, then stops its boot
    /// unit and deletes its interface, so no peer reaches its listener and no rollback, boot or `vpn.converge` brings
    /// it back. Its files and its private DNS stay.
    pub const VPN_HUB_FENCE: &str = "vpn.hub_fence";
    /// Params [`super::hub_switch::HubRetirement`]. On the fenced former hub: deletes the hub interface, file,
    /// forwarding and boot unit, verified gone, and leaves the private DNS zone and its server as they are.
    pub const VPN_HUB_RETIRE: &str = "vpn.hub_retire";
    /// Params [`super::hub_switch::HubRetirement`]. On a hub: changes nothing and answers `{"interface", "listen_port",
    /// "peers": [{"public_key", "last_handshake", "rx_bytes", "tx_bytes"}]}` as the kernel runs it now, the latest
    /// handshake in Unix seconds or null. A hub relocation reads it to prove fresh handshakes with every peer.
    pub const VPN_HUB_HANDSHAKES: &str = "vpn.hub_handshakes";
    /// Params [`super::hub_switch::BrokerPassiveInstall`]. On a broker handoff's destination: installs the pinned
    /// `nats-server`, its unit and its validated config with the source's `server_name`, and leaves
    /// `nats-server.service` stopped until the populated store is imported and verified.
    pub const BROKER_PASSIVE_INSTALL: &str = "broker.passive_install";
    /// Params [`super::hub_switch::BrokerHandoffStage`]. Persists one side of a broker handoff while the old broker
    /// still runs. The source starts its WireGuard HTTPS listener and answers `{"certificate_sha256"}`; the destination
    /// starts pulling, and imports and activates on its own once the source has exported.
    pub const BROKER_HANDOFF_STAGE: &str = "broker.handoff_stage";
    /// Params [`super::hub_switch::BrokerHandoffStep`]. On the source: masks `nats-server.service`, stops it and waits
    /// until its process has exited, then exports the stopped store for the staged pull. The answer may never arrive:
    /// the broker that would carry it is gone.
    pub const BROKER_SOURCE_FENCE: &str = "broker.source_fence";
    /// Params [`super::hub_switch::BrokerHandoffStep`]. On the fenced source: exports the stopped store again, or
    /// answers the existing manifest.
    pub const BROKER_EXPORT: &str = "broker.export";
    /// Params [`super::hub_switch::BrokerHandoffStep`]. On the destination: one staged pull over WireGuard HTTPS and
    /// the verified import of the store; the broker stays stopped.
    pub const BROKER_PULL_IMPORT: &str = "broker.pull_import";
    /// Params [`super::hub_switch::BrokerHandoffStep`]. On the destination: starts the imported broker and records that
    /// it accepts writes, after which no rollback restarts the fenced source.
    pub const BROKER_ACTIVATE: &str = "broker.activate";
    /// Params [`super::hub_switch::BrokerHandoffStep`]. On the fenced source: stops serving, removes the staged archive
    /// and its TLS identity, and keeps the broker masked for good.
    pub const BROKER_RETIRE: &str = "broker.retire";
    /// Params `{"pool"?, "size"}` ([`super::storage::PoolExpandRequest`]). Expands an Incus-managed
    /// file-backed Btrfs storage pool online and returns [`super::storage::PoolExpandResult`].
    pub const NODE_POOL_EXPAND: &str = "node.pool_expand";
    /// No params. Ensures this node's ECDSA P-256 Incus peer client keypair under
    /// `<state>/incus-peer/` and answers `{"certificate_pem", "fingerprint"}`. Never returns the
    /// private key.
    pub const INCUS_PEER_CLIENT_IDENTITY: &str = "incus.peer_client_identity";
    /// Params `{"bind_address", "peer_source_ip", "client_name", "client_cert_pem"}`.
    /// Configures the local Incus HTTPS listener, registers the `/32` private LAN firewall rule
    /// when `peer_source_ip` is RFC1918 private, trusts `client_cert_pem` restricted to the
    /// production release project, and answers
    /// `{"https_address", "server_cert_pem", "server_cert_fingerprint"}`.
    pub const INCUS_PEER_TRUST_ENSURE: &str = "incus.peer_trust_ensure";
    /// Runs on a split production Instance's `worker_node`: builds the release in preparation,
    /// clones the worker release container (Processes + Schedules, no FrankenPHP), exposes any
    /// internal LAN services (SSR / Nightwatch) via Incus `proxy` devices + `/32` LAN firewall
    /// rules, pre-warms those exposed services, stages the stripped web workspace into
    /// `workspace-stage-<id>`, snapshots it, and pushes it incrementally over Incus `:8444` to
    /// the web node.
    pub const INSTANCE_SPLIT_WORKER_PREPARE: &str = "instance.split_worker_prepare";
    /// Runs on a split production Instance's web node (`instance.node`) for both `deploy` and
    /// `rollback`: materializes (or wakes for rollback) the slim web release container backed by
    /// a local CoW workspace volume cloned from the pushed staging snapshot, installs web `.env`,
    /// `Access`, and FrankenPHP (no Processes or Schedules), runs readiness checks, switches
    /// Caddy, verifies public HTTPS `/up`, and drains/retires the previous web release.
    pub const INSTANCE_SPLIT_WEB_DEPLOY: &str = "instance.split_web_deploy";
    /// Runs on a split production Instance's `worker_node` to coordinate cutover phases around
    /// [`INSTANCE_SPLIT_WEB_DEPLOY`]: `quiesce_previous`, `rollback_prepare`,
    /// `activate_candidate`, and `abort_candidate`; a split web transfer adds `restore_quiesced`.
    pub const INSTANCE_SPLIT_WORKER_CUTOVER: &str = "instance.split_worker_cutover";
    /// Runs one bounded GitHub Actions Scale Set job with a sealed one-use JIT config
    /// ([`super::scaleset::RunAssignment`]: Linux Incus [`super::scaleset::RunRequest`] or native
    /// macOS [`super::scaleset::MacosRunRequest`]), then verifies cleanup.
    pub const CI_SCALESET_RUN: &str = "ci.scaleset_run";
    /// Signs one Hub-approved macOS release artifact on `mini` via shared JetStream object
    /// channels ([`super::macos_signing::SignOrder`] -> [`super::macos_signing::SignReceipt`]:
    /// `.app` ZIP via [`super::macos_signing::AppSignOrder`] or standalone arm64 binary `tar.gz`
    /// via [`super::macos_signing::BinarySignOrder`]).
    pub const MACOS_APP_SIGN: &str = "macos.app_sign";
    /// Downloads, verifies (SHA-256 + deep `codesign` + Team ID + helpers + optional CEF pin),
    /// and atomically installs one Hub-approved signed macOS `.app` release on a managed Mac
    /// with 1-version local rollback ([`super::macos_app_install::AppInstallOrder`] ->
    /// [`super::macos_app_install::AppInstallReceipt`]).
    pub const MACOS_APP_INSTALL: &str = "macos.app_install";
    /// Runs one Hub-approved generic iOS device delivery phase (`prepare` or `deliver`) on a
    /// physical macOS delivery host with a root-owned `ios-delivery.toml` policy
    /// ([`super::ios_delivery::IosDeliveryOrder`] ->
    /// [`super::ios_delivery::IosDeliveryReceipt`]).
    pub const MACOS_IOS_DELIVERY: &str = "macos.ios_delivery";

    /// Every action kind the Hub sends to an agent.
    pub const ALL: &[&str] = &[
        PING,
        BULK_OFFER,
        BULK_FETCH,
        BULK_RELEASE,
        ROLE_ADD,
        ROLE_REMOVE,
        NODE_REMOVE,
        NODE_SETUP,
        NODE_CONVERGE,
        NODE_APT_UPGRADE,
        PKI_RENEW,
        CLUSTER_ROUTER_PREPARE,
        CLUSTER_CADDY_CONFIGURE,
        CLUSTER_ROUTER_PROBE,
        ROUTE_CADDY_CONVERGE,
        METRICS_EXPORTER_CONVERGE,
        METRICS_EXPORTER_REMOVE,
        METRICS_CADVISOR_CONVERGE,
        METRICS_CADVISOR_REMOVE,
        METRICS_CADDY_CONFIGURE,
        ROUTE_CADDY_CHANGE,
        ROUTE_CADDY_SWITCH,
        ROUTE_INGRESS_WATCH,
        ROUTE_CACHE_PURGE,
        DATABASE_SERVER_CREATE,
        DATABASE_SERVER_RESTART,
        DATABASE_CREATE,
        DATABASE_REGISTER,
        DATABASE_TEST_CLEAN,
        DATABASE_DESTROY,
        DATABASE_USER_CREATE,
        DATABASE_SERVER_DESTROY,
        DATABASE_SERVER_TRANSFER_EXPORT,
        DATABASE_SERVER_TRANSFER_IMPORT,
        DATABASE_SERVER_TRANSFER_RETIRE,
        DATABASE_SERVER_TRANSFER_RESTORE,
        DATABASE_IMPORT,
        DATABASE_WRITE,
        WEBSOCKET_LISTENER,
        INSTANCE_CREATE,
        INSTANCE_REPLICA,
        INSTANCE_MAILPIT_SETUP,
        INSTANCE_DEPLOY,
        INSTANCE_DESTROY,
        INSTANCE_CHECK,
        INSTANCE_EXEC,
        INSTANCE_TASK_EXPORT,
        INSTANCE_TASK_VERIFY,
        INSTANCE_TASK_MERGE_BASE,
        INSTANCE_TASK_SYNC,
        INSTANCE_ROLLBACK,
        INSTANCE_RELEASE_READ,
        INSTANCE_RELEASE_ENVIRONMENT,
        INSTANCE_CAPACITY_READ,
        INSTANCE_SOURCE_READ,
        INSTANCE_SETUP,
        PROJECT_SOURCE,
        PROCESS_CREATE,
        PROCESS_UPDATE,
        INSTANCE_SLEEP,
        INSTANCE_SLEEP_FROZEN,
        INSTANCE_WAKE,
        INSTANCE_WAKE_TASK,
        INSTANCE_DEV_ENV,
        INSTANCE_LOGS,
        INSTANCE_TRANSFER_EXPORT,
        INSTANCE_TRANSFER_IMPORT,
        INSTANCE_TRANSFER_PUBLISH_CONN,
        INSTANCE_TRANSFER_RESTORE,
        LOG_STREAMS_APPLY,
        PROCESS_START,
        PROCESS_STOP,
        PROCESS_RESTART,
        PROCESS_DESTROY,
        PROCESS_INSTALL_INSTANCE_DEFINITIONS,
        SCHEDULE_CREATE,
        SCHEDULE_ENABLE,
        SCHEDULE_DISABLE,
        SCHEDULE_RUN,
        SCHEDULE_DESTROY,
        SCHEDULE_INSTALL_INSTANCE_DEFINITIONS,
        INSTANCE_CONNECTION_ENVIRONMENT,
        INSTANCE_SYNC_ENVIRONMENT,
        CONN_SESSION_ISSUE,
        CONN_HOST_SESSION_ISSUE,
        CONN_SESSION_REVOKE,
        REMOTE_CONTROL_DROP_PEER,
        DEVICES_CONVERGE,
        REMOTE_CONTROL_TERMINAL_CONVERGE,
        FIREWALL_APPLY,
        FIREWALL_UFW_RETIRE,
        TOOL_INSTALL,
        TOOL_UPDATE,
        TOOL_REMOVE,
        TOOL_CONVERGE,
        TOOL_APT_REPOSITORY_ADD,
        TOOL_APT_REPOSITORY_REMOVE,
        TOOL_MANAGER_LIST,
        VPN_CONVERGE,
        DNS_CONVERGE,
        NODE_WIREGUARD_CONVERGE,
        NODE_WIREGUARD_LAN_PEERS,
        HUB_SWITCH_PREPARE,
        HUB_SWITCH_EXECUTE,
        HUB_SWITCH_CONFIRM,
        HUB_SWITCH_ROLLBACK,
        VPN_HUB_FENCE,
        VPN_HUB_RETIRE,
        VPN_HUB_HANDSHAKES,
        BROKER_PASSIVE_INSTALL,
        BROKER_HANDOFF_STAGE,
        BROKER_SOURCE_FENCE,
        BROKER_EXPORT,
        BROKER_PULL_IMPORT,
        BROKER_ACTIVATE,
        BROKER_RETIRE,
        NODE_POOL_EXPAND,
        INCUS_PEER_CLIENT_IDENTITY,
        INCUS_PEER_TRUST_ENSURE,
        INSTANCE_SPLIT_WORKER_PREPARE,
        INSTANCE_SPLIT_WEB_DEPLOY,
        INSTANCE_SPLIT_WORKER_CUTOVER,
        CI_SCALESET_RUN,
        MACOS_APP_SIGN,
        MACOS_APP_INSTALL,
        MACOS_IOS_DELIVERY,
    ];
}

/// The systemd unit the agent runs as when `ORBIT_AGENT_UNIT` is unset.
pub const DEFAULT_AGENT_UNIT: &str = "orbit-agent.service";

/// NATS subjects. Each takes the configured subject prefix.
pub mod subject {
    /// `_INBOX.<node>`: the inbox prefix of the node's agent. Its replies (JetStream acks, pulled
    /// orders) arrive under it, and its NATS user may subscribe to nothing else.
    pub fn inbox(node: &str) -> String {
        format!("_INBOX.{node}")
    }

    /// Checks that a node supplied a reply subject inside its own private inbox.
    pub fn own_inbox(node: &str, reply: &str) -> bool {
        let mut tokens = reply.split('.');
        super::is_subject_token(node)
            && tokens.next() == Some("_INBOX")
            && tokens.next() == Some(node)
            && tokens.next().is_some_and(super::is_subject_token)
            && tokens.all(super::is_subject_token)
    }

    /// `<prefix>.events.<type>`: one record event, such as `orbit.events.instance.updated`. Only the Hub publishes
    /// here; API clients subscribe to [`events_all`].
    pub fn events(prefix: &str, event_type: &str) -> String {
        format!("{prefix}.events.{event_type}")
    }

    /// Wildcard that matches every record event.
    pub fn events_all(prefix: &str) -> String {
        format!("{prefix}.events.>")
    }

    /// One profile's live event, or its wildcard when `event_type` is `>`.
    pub fn profile_events(prefix: &str, profile: i64, event_type: &str) -> String {
        format!("{prefix}.profiles.{profile}.{event_type}")
    }

    /// Wildcard for all profile events, for the Hub's events stream.
    pub fn profiles_all(prefix: &str) -> String {
        format!("{prefix}.profiles.>")
    }

    /// `<prefix>.agent.<node>.orders`: the node's orders, one per whole action, on the orders stream.
    pub fn orders(prefix: &str, node: &str) -> String {
        format!("{prefix}.agent.{node}.orders")
    }

    /// Wildcard that matches every node's orders.
    pub fn orders_all(prefix: &str) -> String {
        format!("{prefix}.agent.*.orders")
    }

    /// `<prefix>.agent.<node>.receipts`: the node's receipts, one per order, on the receipts stream.
    pub fn receipts(prefix: &str, node: &str) -> String {
        format!("{prefix}.agent.{node}.receipts")
    }

    /// Wildcard that matches every node's receipts.
    pub fn receipts_all(prefix: &str) -> String {
        format!("{prefix}.agent.*.receipts")
    }

    /// The node a receipt subject names, or None when the subject is not a receipt subject.
    pub fn receipt_node<'a>(prefix: &str, subject: &'a str) -> Option<&'a str> {
        subject
            .strip_prefix(prefix)?
            .strip_prefix(".agent.")?
            .strip_suffix(".receipts")
            .filter(|node| super::is_subject_token(node))
    }

    /// `<prefix>.agent.<node>.schedule_runs`: one [`super::ScheduleRun`] request per ended Schedule run. The Hub
    /// answers [`super::ScheduleRunReply`] once it holds the run; until then the node keeps the run and sends it again.
    pub fn schedule_runs(prefix: &str, node: &str) -> String {
        format!("{prefix}.agent.{node}.schedule_runs")
    }

    /// Wildcard that matches every node's Schedule runs.
    pub fn schedule_runs_all(prefix: &str) -> String {
        format!("{prefix}.agent.*.schedule_runs")
    }

    /// `<prefix>.agent.<node>.power`: one [`super::PowerNotice`] request for a local idle sleep or wake on a visit.
    /// The Hub answers [`super::PowerNoticeReply`] once its record
    /// follows; until then the node sends the notice again.
    pub fn power(prefix: &str, node: &str) -> String {
        format!("{prefix}.agent.{node}.power")
    }

    /// Wildcard that matches every node's power notices.
    pub fn power_all(prefix: &str) -> String {
        format!("{prefix}.agent.*.power")
    }

    /// The node a power notice subject names, or None when the subject is not one.
    pub fn power_node<'a>(prefix: &str, subject: &'a str) -> Option<&'a str> {
        subject
            .strip_prefix(prefix)?
            .strip_prefix(".agent.")?
            .strip_suffix(".power")
            .filter(|node| super::is_subject_token(node))
    }

    /// The node a Schedule run subject names, or None when the subject is not one.
    pub fn schedule_runs_node<'a>(prefix: &str, subject: &'a str) -> Option<&'a str> {
        subject
            .strip_prefix(prefix)?
            .strip_prefix(".agent.")?
            .strip_suffix(".schedule_runs")
            .filter(|node| super::is_subject_token(node))
    }

    /// `<prefix>.agent.<node>.progress`: one [`super::Progress`] per phase of a running whole action. Plain NATS, not
    /// stored: the receipt carries every phase again.
    pub fn progress(prefix: &str, node: &str) -> String {
        format!("{prefix}.agent.{node}.progress")
    }

    /// Wildcard that matches every node's progress.
    pub fn progress_all(prefix: &str) -> String {
        format!("{prefix}.agent.*.progress")
    }

    /// The node a progress subject names, or None when the subject is not a progress subject.
    pub fn progress_node<'a>(prefix: &str, subject: &'a str) -> Option<&'a str> {
        subject
            .strip_prefix(prefix)?
            .strip_prefix(".agent.")?
            .strip_suffix(".progress")
            .filter(|node| super::is_subject_token(node))
    }

    /// `<prefix>.logs.<node>.<stream>`: the `log.lines` and `log.ended` events of one live log stream.
    pub fn log_stream(prefix: &str, node: &str, stream: &str) -> String {
        format!("{prefix}.logs.{node}.{stream}")
    }

    /// `<prefix>.agent.<node>.object`: the node's requests to the Hub for object chunks or GitHub credentials.
    /// The Hub answers only on the node's own inbox.
    pub fn object_read(prefix: &str, node: &str) -> String {
        format!("{prefix}.agent.{node}.object")
    }

    /// `<prefix>.agent.<node>.rpc`: the Hub's calls to the node ([`super::rpc`]), Core NATS request/reply. Only the
    /// Hub publishes here; the node answers once on each request's reply subject.
    pub fn rpc(prefix: &str, node: &str) -> String {
        format!("{prefix}.agent.{node}.rpc")
    }

    /// Wildcard that matches every node's object relay requests.
    pub fn object_read_all(prefix: &str) -> String {
        format!("{prefix}.agent.*.object")
    }

    /// The node an object relay subject names, or None when the subject is not one.
    pub fn object_read_node<'a>(prefix: &str, subject: &'a str) -> Option<&'a str> {
        subject
            .strip_prefix(prefix)?
            .strip_prefix(".agent.")?
            .strip_suffix(".object")
            .filter(|node| super::is_subject_token(node))
    }
}

/// JetStream names (Orbit's ADR 0271): one orders stream and one receipts stream per subject prefix.
pub mod stream {
    fn name(prefix: &str, kind: &str) -> String {
        format!("{}_{kind}", prefix.to_ascii_uppercase().replace('-', "_"))
    }

    /// The orders stream: work queue, kept until the node acknowledges each order.
    pub fn orders(prefix: &str) -> String {
        name(prefix, "ORDERS")
    }

    /// The replay stream for fleet and profile events.
    pub fn events(prefix: &str) -> String {
        name(prefix, "EVENTS")
    }

    /// The receipts stream: work queue, kept until the Hub acknowledges each receipt.
    pub fn receipts(prefix: &str) -> String {
        name(prefix, "RECEIPTS")
    }

    /// Limits-retained Conn observations. Tasks and Conn can use separate consumers.
    pub fn conn_observations(prefix: &str) -> String {
        name(prefix, "CONN_OBSERVATIONS")
    }

    /// The durable consumer one node's agent pulls its orders from.
    pub fn node_consumer(node: &str) -> String {
        format!("node-{node}")
    }

    /// The durable consumer the Hub reads every receipt from.
    pub const HUB_RECEIPTS: &str = "hub-receipts";

    /// The durable consumer the Hub reads Conn observations from.
    pub const HUB_CONN: &str = "hub-conn";

    /// Orders one agent runs at once, each on its own task. A long order (a database import) holds one slot.
    pub const ORDER_SLOTS: usize = 8;

    /// How many of a node's orders may be delivered and not yet acknowledged: well above [`ORDER_SLOTS`], so a long
    /// order that keeps sending progress acknowledgements never stops the server from delivering the next one.
    pub const ORDER_ACK_PENDING: i64 = 64;

    #[cfg(test)]
    mod tests {
        #[test]
        fn a_running_order_never_blocks_delivery_of_the_next() {
            assert!(super::ORDER_ACK_PENDING > i64::try_from(super::ORDER_SLOTS).unwrap());
        }
    }
}

/// One whole action for one node, as the Hub publishes it on the orders stream. The id is the
/// order's identity everywhere: the JetStream message id, the agent's journal key and the receipt's
/// `order`. The same Operation step always has the same id, so a resent order is answered from the
/// agent's journal and never runs twice.
///
/// The params are never in the clear: `sealed` is a box only the node's seal key opens, bound to
/// the id, kind, node and expiry ([`Order::sealed`], [`Order::open`]).
///
/// An agent reads every order with the version it runs, the order that updates it included. A
/// member a newer Hub added is ignored; an order with `params` in the clear is refused.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "ArrivedOrder")]
pub struct Order {
    pub id: String,
    pub kind: String,
    /// The params, sealed to the node's public seal key (base64).
    pub sealed: String,
    /// The agent refuses the order after this time: the Hub no longer waits for it.
    pub expires_at: DateTime<Utc>,
}

/// An [`Order`] as it arrives.
#[derive(Deserialize)]
struct ArrivedOrder {
    id: String,
    kind: String,
    sealed: String,
    expires_at: DateTime<Utc>,
    /// Never sent. Its presence means a sender put the params in the clear.
    #[serde(default)]
    params: Option<serde::de::IgnoredAny>,
}

impl TryFrom<ArrivedOrder> for Order {
    type Error = &'static str;

    fn try_from(order: ArrivedOrder) -> Result<Self, Self::Error> {
        if order.params.is_some() {
            return Err("an order's params are sealed, never in the clear");
        }
        Ok(Self {
            id: order.id,
            kind: order.kind,
            sealed: order.sealed,
            expires_at: order.expires_at,
        })
    }
}

/// The agent's answer to one order, on the receipts stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Receipt {
    pub order: String,
    pub result: ActionResult,
}

/// The refusal of an order on the message bus that a node cannot take, or cannot tell the result of, right now. The Hub sends
/// the same order again.
pub const ORDER_UNAVAILABLE: &str = "order.unavailable";

/// One phase of a running whole action: `running` when it starts, then `done`, `skipped` (its result was already there)
/// or `failed`, with its seconds. Values never hold secrets.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Progress {
    pub order: String,
    pub phase: String,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seconds: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// The desired state of a Schedule's systemd timer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScheduleTimerState {
    Enabled,
    Disabled,
}

impl ScheduleTimerState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Enabled => "enabled",
            Self::Disabled => "disabled",
        }
    }
}

/// One Schedule definition in an installation order or a production release.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct ScheduleDefinition {
    pub schedule_id: String,
    pub working_directory: String,
    pub calendar: String,
    /// The secret command goes into the protected Schedule script.
    pub command: String,
    pub timeout_seconds: u32,
    pub desired: ScheduleTimerState,
}

impl std::fmt::Debug for ScheduleDefinition {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.debug_struct("ScheduleDefinition")
            .field("schedule_id", &self.schedule_id)
            .field("desired", &self.desired)
            .finish_non_exhaustive()
    }
}

/// How a Schedule run ended, Orbit's `ScheduleRunStatus`: `success` when systemd's service result is `success`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScheduleRunStatus {
    Success,
    Error,
}

impl ScheduleRunStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Error => "error",
        }
    }
}

/// What started a run of a Schedule's service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScheduleRunTrigger {
    /// Its timer.
    Timer,
    /// `schedule.run`, or an operator on the machine.
    Manual,
}

impl ScheduleRunTrigger {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Timer => "timer",
            Self::Manual => "manual",
        }
    }
}

/// One ended run of a Schedule's service, on a Node or in an Instance. It replaces the old agent's
/// `POST /schedules/{id}/complete`. Values never hold the command or its output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScheduleRun {
    pub instance_id: Option<u64>,
    pub schedule_id: String,
    /// When the service started and what started it. `None` from an agent or a service installed before runs recorded it.
    pub started_at: Option<DateTime<Utc>>,
    pub trigger: Option<ScheduleRunTrigger>,
    /// When the service stopped, by the container's clock.
    pub finished_at: DateTime<Utc>,
    pub status: ScheduleRunStatus,
    /// systemd's `SERVICE_RESULT`: `success`, `exit-code`, `signal`, `timeout`, `core-dump`, ...
    pub result: String,
    /// The command's exit status when it exited; `None` when a signal or the timeout ended it.
    pub exit_code: Option<i32>,
    /// The observed timer state. A report recovered from a stopped release has no observation.
    pub timer_state: Option<ScheduleTimerState>,
}

/// The Hub's answer to a [`ScheduleRun`]: `ok` once the run is recorded or needs no record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScheduleRunReply {
    pub ok: bool,
}

/// A node's notice that it slept an idle Instance or woke one on a visit to `wake.sock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PowerNotice {
    pub instance_id: u64,
    pub power: PowerState,
    /// Captured while the node still holds the Instance, so delayed notices cannot reverse newer changes.
    pub observed_at: DateTime<Utc>,
}

/// A node checks an Instance's idle sleep policy before automatically sleeping it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdleSleepRequest {
    pub idle_instance_id: u64,
}

/// A node checks whether an Instance is an active authoritative development default eligible for
/// automatic idle sleep (used when node-wide idle hibernation is disabled and for headless
/// containers; uses its own field name so older Hubs fail closed instead of approving
/// non-default Instances).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefaultIdleSleepRequest {
    pub idle_default_instance_id: u64,
}

/// Policy classification for a development-default idle sleep check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DefaultSleepPolicy {
    /// Active authoritative Linux development default eligible to auto-sleep now.
    Eligible,
    /// Active authoritative Linux development default explicitly exempted via `never_sleep` or an attached Node service.
    Exempt,
    /// Active authoritative Linux development default temporarily busy with an in-flight Operation.
    Busy,
    /// Not an active authoritative Linux development default (feature, task, staged, production, VM, or unknown).
    Ineligible,
}

/// Whether the Instance is eligible for idle sleep.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdleSleepReply {
    pub eligible: bool,
    /// Present for `DefaultIdleSleepRequest` answers so nodes distinguish explicit exemption from busy/ineligible/unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_policy: Option<DefaultSleepPolicy>,
}

/// An Instance's power, as the Hub records it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PowerState {
    Awake,
    Asleep,
}

/// The Hub's answer to a [`PowerNotice`]. `ok` means the notice was handled or needs no record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PowerNoticeReply {
    pub ok: bool,
}

/// Whether `id` can be an order id: letters, digits, `-` and `.`, at most 100. It names a journal file.
pub fn is_order_id(id: &str) -> bool {
    (1..=100).contains(&id.len())
        && !id.starts_with('.')
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Heartbeat {
    pub node: String,
    pub version: String,
    pub started_at: DateTime<Utc>,
    pub sent_at: DateTime<Utc>,
    /// The agent folder version the agent runs from (`/opt/<prefix>-agent/<version>`), or
    /// `None` when it runs from elsewhere.
    #[serde(default)]
    pub runtime_version: Option<String>,
    /// The SHA-256 of the running agent binary, as lowercase hex.
    #[serde(default)]
    pub sha256: Option<String>,
    /// The last swap of the agent Tool on this node.
    #[serde(default)]
    pub install: Option<InstallRecord>,
    /// The public half of the node's seal key (base64 X25519). The Hub records the first one it
    /// gets and seals every order's params to it.
    pub seal_key: String,
    /// Whether the node sends its Instances' model requests straight to the AI router now: it holds its own router key and
    /// a router to use it with. False from an agent that does not report it.
    #[serde(default)]
    pub ai_router_direct_ready: bool,
    /// The Hub's ed25519 public key the agent pinned ([`bulk::HUB_KEY_VAR`]), unpadded base64url. `None` when it has
    /// pinned none yet, or is from before it could ([`HUB_KEY_PIN_CAPABILITY`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_public_key: Option<String>,
}

/// How the last swap of the agent Tool went. The swap writes it; every heartbeat carries it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InstallRecord {
    /// The `install_id` the agent Tool's install or update answered with.
    pub id: Uuid,
    pub version: String,
    pub previous: String,
    pub outcome: InstallOutcome,
    /// Diagnostic text when the swap fails.
    #[serde(default)]
    pub error: Option<String>,
    /// Machine-readable code when the swap fails.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    /// With `tool.agent_update_busy`: what kept the swap from starting. The running agent stayed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub busy_reason: Option<BusyReason>,
    pub at: DateTime<Utc>,
}

/// Why an agent swap did not start (`tool.agent_update_busy`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BusyReason {
    /// A development replica transfer still streamed from this node.
    ReplicaTransfer,
    /// Orders still ran at the drain deadline.
    ActiveOrders,
    /// Another agent swap was already pending.
    SwapPending,
}

impl BusyReason {
    /// The name the API reports.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReplicaTransfer => "replica_transfer",
            Self::ActiveOrders => "active_orders",
            Self::SwapPending => "swap_pending",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallOutcome {
    /// The swap runs.
    Swapping,
    /// The new version runs and passed its checks.
    Installed,
    /// The new version failed its checks; `current` points at the previous version again and it runs.
    RolledBack,
    /// The new version failed, and the previous version failed its checks after the flip back.
    RollbackFailed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionRequest {
    pub id: Uuid,
    pub kind: String,
    #[serde(default)]
    pub params: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionResult {
    pub id: Uuid,
    pub ok: bool,
    #[serde(default)]
    pub output: serde_json::Value,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_step: Option<String>,
}

impl ActionResult {
    pub fn success(id: Uuid, output: serde_json::Value) -> Self {
        Self {
            id,
            ok: true,
            output,
            error: None,
            error_code: None,
            failed_step: None,
        }
    }

    /// A failed receipt. The error's details travel as its `output`.
    pub fn failure(id: Uuid, error: impl Into<ActionError>) -> Self {
        let error = error.into();
        let details = error.details().cloned().unwrap_or_default();
        Self::failure_with_output(id, error, details)
    }

    /// Builds a failed receipt carrying structured non-secret evidence in `output` alongside the
    /// primary error (for example, explicit assignment-bound `ci.scaleset_run` cleanup proof).
    pub fn failure_with_output(
        id: Uuid,
        error: impl Into<ActionError>,
        output: serde_json::Value,
    ) -> Self {
        let error = error.into();
        Self {
            id,
            ok: false,
            output,
            error: Some(error.message().into()),
            error_code: Some(error.code().into()),
            failed_step: error.phase().map(str::to_owned),
        }
    }

    /// Returns the output or the receipt's typed failure.
    pub fn into_result(self) -> Result<serde_json::Value, ActionError> {
        if self.ok {
            Ok(self.output)
        } else {
            Err(ActionError::from_parts(
                self.error.unwrap_or_else(|| "action failed".into()),
                self.error_code,
                self.failed_step,
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The Hub and the agents upgrade apart, and a stored row outlives a rollback. A member
    /// another version added is ignored: it never fails the order, the request or the row.
    #[test]
    fn wire_and_stored_types_ignore_members_another_version_added() {
        fn read<T: serde::de::DeserializeOwned>(mut value: serde_json::Value) -> T {
            value["added_later"] = json!({"any": "value"});
            serde_json::from_value(value).expect("a member added later is ignored")
        }

        let order: Order = read(json!({
            "id": "op.ping.0", "kind": "ping", "sealed": "box", "expires_at": "2026-12-07T12:00:00Z"
        }));
        assert_eq!(order.id, "op.ping.0");
        let run: ScheduleRun = read(json!({
            "instance_id": 3, "schedule_id": "nightly", "finished_at": "2026-12-07T12:00:00Z",
            "status": "success", "result": "success", "exit_code": 0, "timer_state": null
        }));
        assert_eq!(run.schedule_id, "nightly");
        assert_eq!((run.started_at, run.trigger), (None, None));
        let idle: IdleSleepRequest = read(json!({"idle_instance_id": 3}));
        assert_eq!(idle.idle_instance_id, 3);
        let default_idle: DefaultIdleSleepRequest = read(json!({"idle_default_instance_id": 7}));
        assert_eq!(default_idle.idle_default_instance_id, 7);
        // Distinct field name guarantees older Hubs fail closed on DefaultIdleSleepRequest.
        assert!(
            serde_json::from_value::<IdleSleepRequest>(json!({"idle_default_instance_id": 7}))
                .is_err()
        );
        assert!(
            serde_json::from_value::<PowerNotice>(json!({"idle_default_instance_id": 7})).is_err()
        );
        let settings: RoleSettings = read(json!({"caddy_http_port": 8080}));
        assert_eq!(settings.caddy_http_port, Some(8080));
        let check: HealthCheck = read(json!({"command": ["true"]}));
        assert_eq!(check.command, ["true"]);

        // A firewall rule is the exception: a member the agent ignored would widen the rule.
        let rule = json!({
            "id": 1, "action": "allow", "port": "443", "protocol": "tcp", "source": "any",
            "added_later": "eth0"
        });
        assert!(serde_json::from_value::<firewall::FirewallRule>(rule).is_err());

        let chunk: object::ReadRequest = read(json!({"name": "transfer-1", "after": 0}));
        assert_eq!(chunk.name, "transfer-1");
        let expand: storage::PoolExpandRequest = read(json!({"size": 1}));
        assert_eq!(expand.size, 1);
        let credential: github_credentials::Request =
            read(json!({"instance_id": 3, "repository_path": null}));
        assert_eq!(credential.instance_id, 3);
    }

    #[test]
    fn login_users() {
        for ok in ["orbit", "nckrtl", "_svc", "a-1"] {
            assert!(is_login_user(ok), "{ok}");
        }
        for bad in ["root", "", "Orbit", "-x", "a b", "a'b", &"a".repeat(33)] {
            assert!(!is_login_user(bad), "{bad:?}");
        }
    }

    #[test]
    fn name_prefixes() {
        for ok in ["orbit", "orbit-alt", "o1"] {
            assert!(is_name_prefix(ok), "{ok}");
        }
        for bad in [
            "",
            "Orbit",
            "1orbit",
            "orbit_alt",
            "orbit.alt",
            &"a".repeat(27),
        ] {
            assert!(!is_name_prefix(bad), "{bad:?}");
        }
    }

    #[test]
    fn subjects() {
        let p = DEFAULT_SUBJECT_PREFIX;
        assert_eq!(subject::orders(p, "local"), "orbit.agent.local.orders");
        assert_eq!(
            subject::receipts("next", "local"),
            "next.agent.local.receipts"
        );
        assert_eq!(subject::receipts_all(p), "orbit.agent.*.receipts");
        assert_eq!(
            subject::receipt_node("alt", "alt.agent.beast.receipts"),
            Some("beast")
        );
        assert_eq!(subject::receipt_node("alt", "alt.agent.beast.orders"), None);
        assert_eq!(
            subject::receipt_node("alt", "orbit.agent.beast.receipts"),
            None
        );
        assert_eq!(stream::orders("orbit-alt"), "ORBIT_ALT_ORDERS");
        assert_eq!(stream::receipts(p), "ORBIT_RECEIPTS");
        assert!(is_order_id("4c1f-0a.3"));
        assert!(!is_order_id("../etc"));
        assert!(!is_order_id(""));
        assert_eq!(
            subject::log_stream("alt", "beast", "3f9c2a6b0d1e4f5a8b7c6d5e4f3a2b1c"),
            "alt.logs.beast.3f9c2a6b0d1e4f5a8b7c6d5e4f3a2b1c"
        );
        assert_eq!(
            subject::object_read("alt", "beast"),
            "alt.agent.beast.object"
        );
        assert_eq!(subject::object_read_all("alt"), "alt.agent.*.object");
        assert_eq!(
            subject::object_read_node("alt", "alt.agent.beast.object"),
            Some("beast")
        );
        assert_eq!(
            subject::object_read_node("alt", "alt.agent.a.b.object"),
            None
        );
        assert_eq!(subject::inbox("beast"), "_INBOX.beast");
    }

    #[test]
    fn replies_require_a_concrete_subject_in_the_nodes_own_inbox() {
        for valid in ["_INBOX.a.x", "_INBOX.a.mux.request-01"] {
            assert!(subject::own_inbox("a", valid), "{valid:?}");
        }
        for invalid in [
            "_INBOX.b.x",
            "_INBOX.ab.x",
            "$JS.API.STREAM.DELETE.ORBIT_ORDERS",
            "$KV.orbit_presence.victim",
            "_INBOX.a",
            "_INBOX.a.",
            "_INBOX.a.x.",
            "_INBOX.a..b",
            "_INBOX.a.*",
            "_INBOX.a.x.>",
            "_INBOX.a.x*y",
            "_INBOX.a.x y",
            "_INBOX.a.x\ty",
            "_INBOX.a.x\ny",
            "_INBOX.a.x\0y",
            "_INBOX.a.x\u{a0}y",
            "_INBOX.a.x\u{7f}y",
        ] {
            assert!(!subject::own_inbox("a", invalid), "{invalid:?}");
        }
        for node in ["", "a.b", "*", ">", "a b", "a\tb", "a\0b"] {
            assert!(
                !subject::own_inbox(node, &format!("_INBOX.{node}.x")),
                "{node:?}"
            );
        }
    }

    #[test]
    fn subject_tokens() {
        assert!(is_subject_token("orbit"));
        assert!(is_subject_token("node-1"));
        for bad in ["", "a.b", "a*", ">", "a b"] {
            assert!(!is_subject_token(bad), "{bad:?}");
        }
    }

    #[test]
    fn process_install_kind() {
        assert_eq!(
            action::PROCESS_INSTALL_INSTANCE_DEFINITIONS,
            "process.install_instance_definitions"
        );
    }

    #[test]
    fn schedule_kinds() {
        assert_eq!(action::SCHEDULE_CREATE, "schedule.create");
        assert_eq!(action::SCHEDULE_ENABLE, "schedule.enable");
        assert_eq!(action::SCHEDULE_DISABLE, "schedule.disable");
        assert_eq!(action::SCHEDULE_RUN, "schedule.run");
        assert_eq!(action::SCHEDULE_DESTROY, "schedule.destroy");
        assert_eq!(
            action::SCHEDULE_INSTALL_INSTANCE_DEFINITIONS,
            "schedule.install_instance_definitions"
        );
    }

    #[test]
    fn instance_exec_kind() {
        assert_eq!(action::INSTANCE_EXEC, "instance.exec");
        assert!(action::ALL.contains(&action::INSTANCE_EXEC));
    }

    #[test]
    fn instance_mailpit_setup_kind() {
        assert_eq!(action::INSTANCE_MAILPIT_SETUP, "instance.mailpit_setup");
    }

    #[test]
    fn roles() {
        assert!(is_role("app-dev"));
        assert!(is_role("vpn"));
        assert!(is_role("dns"));
        assert!(is_role("nats"));
        assert!(is_role("bus"));
        assert!(!is_role("relay"));
    }

    #[test]
    fn role_conflicts_are_symmetric_and_match_orbit_registry() {
        for &(a, b) in ROLE_CONFLICT_PAIRS {
            assert!(is_role(a), "unknown role {a} in ROLE_CONFLICT_PAIRS");
            assert!(is_role(b), "unknown role {b} in ROLE_CONFLICT_PAIRS");
            assert_ne!(a, b);
            assert!(roles_conflict(a, b), "expected conflict for ({a}, {b})");
            assert!(roles_conflict(b, a), "expected conflict for ({b}, {a})");
        }
        for &role in ROLES {
            assert!(!roles_conflict(role, role), "self conflict for {role}");
            assert!(
                !roles_conflict("websocket", role),
                "websocket should share a node with {role}"
            );
            // The broker starts next to the Hub and may later run anywhere.
            assert!(
                !roles_conflict("nats", role),
                "nats should share a node with {role}"
            );
            assert!(
                !roles_conflict("bus", role),
                "bus should share a node with {role}"
            );
            assert!(
                !roles_conflict("mail-dev", role),
                "mail-dev should share a node with {role}"
            );
        }
        for (a, b) in [
            ("app-prod", "database"),
            ("app-prod", "ingress"),
            ("app-prod", "vpn"),
            ("app-dev", "database"),
            ("app-dev", "vpn"),
            (LEGACY_HUB_ROLE, "vpn"),
            (LEGACY_HUB_ROLE, "websocket"),
            ("ingress", "vpn"),
            ("dns", "vpn"),
            ("dns", LEGACY_HUB_ROLE),
            ("hub", "vpn"),
            ("hub", "websocket"),
            ("hub", "dns"),
            ("hub", "nats"),
        ] {
            assert!(!roles_conflict(a, b), "unexpected conflict for ({a}, {b})");
            assert!(!roles_conflict(b, a), "unexpected conflict for ({b}, {a})");
        }
    }

    #[test]
    fn the_hub_role_has_two_names_with_the_same_rules() {
        assert_eq!(other_hub_role_name("hub"), Some(LEGACY_HUB_ROLE));
        assert_eq!(other_hub_role_name(LEGACY_HUB_ROLE), Some("hub"));
        assert!(roles_conflict("hub", LEGACY_HUB_ROLE));
        assert_eq!(ownership_name(LEGACY_HUB_ROLE), ownership_name("hub"));
        assert_eq!(ownership_name("vpn"), "vpn");
        for &role in ROLES.iter().filter(|role| !is_hub_role(role)) {
            assert_eq!(other_hub_role_name(role), None, "{role}");
            assert_eq!(
                roles_conflict("hub", role),
                roles_conflict(LEGACY_HUB_ROLE, role),
                "{role}"
            );
        }
    }

    #[test]
    fn singleton_roles_match_orbit_registry() {
        for &role in SINGLETON_ROLES {
            assert!(is_role(role), "unknown role {role} in SINGLETON_ROLES");
            assert!(is_singleton_role(role));
        }
        for role in [
            "hub",
            LEGACY_HUB_ROLE,
            "vpn",
            "dns",
            "websocket",
            "mail-dev",
            "nats",
            "bus",
        ] {
            assert!(is_singleton_role(role), "{role} should be singleton");
        }
        for role in ["app-dev", "app-prod", "database", "ingress", "unknown"] {
            assert!(!is_singleton_role(role), "{role} should not be singleton");
        }
    }

    #[test]
    fn mutable_roles_match_orbit_registry() {
        for &role in IMMUTABLE_ROLES {
            assert!(is_role(role), "unknown role {role} in IMMUTABLE_ROLES");
            assert!(!is_mutable_role(role));
        }
        assert!(!is_mutable_role("vpn"));
        assert!(!is_mutable_role("dns"));
        assert!(!is_mutable_role("nats"));
        assert!(!is_mutable_role("unknown"));
        for role in [
            "hub",
            LEGACY_HUB_ROLE,
            "app-dev",
            "app-prod",
            "database",
            "websocket",
            "mail-dev",
            "ingress",
            "bus",
        ] {
            assert!(is_mutable_role(role), "{role} should be mutable");
        }
    }

    #[test]
    fn heartbeat_round_trip() {
        let hb = Heartbeat {
            node: "local".into(),
            version: "0.1.0".into(),
            started_at: Utc::now(),
            sent_at: Utc::now(),
            runtime_version: Some("v2".into()),
            sha256: Some("a".repeat(64)),
            install: Some(InstallRecord {
                id: Uuid::new_v4(),
                version: "v2".into(),
                previous: "v1".into(),
                outcome: InstallOutcome::RolledBack,
                error: Some("tool.agent_health_check_failed: no heartbeat".into()),
                error_code: Some("tool.agent_health_check_failed".into()),
                busy_reason: None,
                at: Utc::now(),
            }),
            seal_key: seal::SealKey::generate().public(),
            ai_router_direct_ready: true,
            hub_public_key: Some("A".repeat(43)),
        };
        let back: Heartbeat = serde_json::from_slice(&serde_json::to_vec(&hb).unwrap()).unwrap();
        assert_eq!(hb, back);
        let wire = serde_json::to_value(&hb).unwrap();
        assert_eq!(wire["install"]["outcome"], "rolled_back");
        assert!(wire["install"].get("busy_reason").is_none());
    }

    #[test]
    fn a_heartbeat_without_a_seal_key_is_refused() {
        let hb = json!({
            "node": "local", "version": "0.1.0",
            "started_at": "2026-12-07T10:00:00Z", "sent_at": "2026-12-07T10:00:05Z"
        });
        assert!(serde_json::from_value::<Heartbeat>(hb.clone()).is_err());
        let mut with_key = hb;
        with_key["seal_key"] = json!("k");
        let hb: Heartbeat = serde_json::from_value(with_key).unwrap();
        assert_eq!(hb.runtime_version, None);
        assert_eq!(hb.install, None);
        assert!(
            !hb.ai_router_direct_ready,
            "an earlier agent uses the relay"
        );
        assert_eq!(hb.hub_public_key, None);
    }

    #[test]
    fn an_order_with_params_in_the_clear_is_refused() {
        let clear = json!({
            "id": "op.0", "kind": "ping", "params": {"password": "x"}, "sealed": "AA==",
            "expires_at": "2026-12-07T10:00:00Z"
        });
        assert!(serde_json::from_value::<Order>(clear).is_err());
    }

    #[test]
    fn action_round_trip() {
        let req = ActionRequest {
            id: Uuid::new_v4(),
            kind: "ping".into(),
            params: json!({"a": 1}),
        };
        let back: ActionRequest =
            serde_json::from_slice(&serde_json::to_vec(&req).unwrap()).unwrap();
        assert_eq!(req, back);

        let res = ActionResult::failure(req.id, "boom");
        let back: ActionResult =
            serde_json::from_slice(&serde_json::to_vec(&res).unwrap()).unwrap();
        assert_eq!(res, back);
    }

    #[test]
    fn action_request_params_default() {
        let req: ActionRequest =
            serde_json::from_value(json!({"id": Uuid::nil(), "kind": "ping"})).unwrap();
        assert_eq!(req.params, serde_json::Value::Null);
    }

    #[test]
    fn action_all_has_unique_non_empty_kinds() {
        let mut seen = std::collections::HashSet::new();
        for kind in action::ALL {
            assert!(!kind.is_empty());
            assert!(seen.insert(*kind), "duplicate action kind {kind}");
        }
        assert!(!action::ALL.is_empty());
        assert_eq!(seen.len(), action::ALL.len());
    }
}

#[cfg(test)]
mod canonical_path_tests {
    use super::{is_canonical_path, is_valid_branch, is_workspace_file};

    #[test]
    fn canonical_paths() {
        for ok in ["/", "/srv/workspace", "/srv/workspace/.env", "/srv/a..b"] {
            assert!(is_canonical_path(ok), "{ok}");
        }
        let long = format!("/{}", "a".repeat(4096));
        for bad in [
            "",
            "srv",
            "/srv/workspace/",
            "/srv//workspace",
            "/srv/./workspace",
            "/srv/workspace/.",
            "/srv/../etc",
            "/srv/work\nspace",
            long.as_str(),
        ] {
            assert!(!is_canonical_path(bad), "{bad}");
        }
    }

    #[test]
    fn workspace_files_stay_inside_the_instance_workspace() {
        for ok in ["/srv/workspace/.env", "/srv/workspace/apps/web/.env"] {
            assert!(is_workspace_file(ok), "{ok}");
        }
        for bad in [
            "/etc/orbit/hub.env",
            "/etc/orbit/agent.env",
            "/var/lib/orbit/processes/7/a.env",
            "/srv/workspace",
            "/srv/workspace/",
            "/srv/workspace2/.env",
            "/srv/workspace/../etc/shadow",
            "/srv/workspace/./.env",
            "srv/workspace/.env",
        ] {
            assert!(!is_workspace_file(bad), "{bad}");
        }
    }

    #[test]
    fn valid_branches_match_git_ref_rules() {
        for ok in [
            "main",
            "release/1.2",
            "release/2.0+lts",
            "dependabot/npm_and_yarn/@types/node-20",
            "fix/#123",
            "feature/café",
            "orbit/unborn",
        ] {
            assert!(is_valid_branch(ok), "{ok}");
        }
        let long = "b".repeat(256);
        for bad in [
            "",
            "HEAD",
            "@",
            "-x",
            "/a",
            "a/",
            ".a",
            "a.",
            "a..b",
            "a//b",
            "a/.b",
            "a@{1}",
            "a b",
            "a\tb",
            "a\nb",
            "a~1",
            "a^1",
            "a:b",
            "a?b",
            "a*b",
            "a[b",
            "a\\b",
            "a.lock",
            "a.LOCK",
            "a.lock/b",
            "a.LOCK/b",
            long.as_str(),
        ] {
            assert!(!is_valid_branch(bad), "{bad:?}");
        }
    }
}
