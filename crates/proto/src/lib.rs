//! Message types and NATS subjects shared by the Orbit Gateway and agent.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub mod caddyfile;
pub mod docker;
pub mod health_check;
pub mod object;
pub mod role_settings;
pub mod seal;
pub mod state;
pub mod version;

pub use health_check::{DEFAULT_HEALTH_SECONDS, HealthCheck, HealthCheckError, MAX_HEALTH_SECONDS};
pub use role_settings::{RoleSettingError, RoleSettings};

/// The NATS subject prefix when `ORBIT_SUBJECT_PREFIX` is unset. The Gateway and every agent
/// must use the same prefix.
pub const DEFAULT_SUBJECT_PREFIX: &str = "orbit";

/// Whether `token` can stand as one NATS subject token (a node name or the subject prefix).
pub fn is_subject_token(token: &str) -> bool {
    !token.is_empty() && !token.contains(['.', '*', '>', ' '])
}

/// Whether `path` is a canonical absolute path a Process may name inside an Instance (a working
/// directory, an environment file, a mount): `/`, or `/` and segments other than empty, `.` and
/// `..`, so no trailing slash or `//`; at most 4096 bytes and no control character. The Gateway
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
/// Process root-only secrets. A node Process takes no environment file. The Gateway admits and
/// the agent renders by this one rule (Orbit's `ContainerProcesses::assertWorkspacePath`).
#[must_use]
pub fn is_workspace_file(path: &str) -> bool {
    is_canonical_path(path)
        && path
            .strip_prefix(INSTANCE_WORKSPACE)
            .is_some_and(|rest| rest.len() > 1 && rest.starts_with('/'))
}

/// Whether `branch` is a Git branch name (`git check-ref-format --branch` rules, at most 255
/// bytes) that cannot read as an option or leave `refs/heads`. Shared by the Gateway and the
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

/// Whether `prefix` can prefix every name the Gateway and agent make from it: Linux user names
/// (`<prefix>-caddy` stays within 32 characters), unit names, folders and Docker names.
pub fn is_name_prefix(prefix: &str) -> bool {
    (1..=26).contains(&prefix.len())
        && prefix.starts_with(|c: char| c.is_ascii_lowercase())
        && prefix
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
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

/// How often the agent publishes a heartbeat.
pub const HEARTBEAT_INTERVAL_SECS: u64 = 5;

/// A node counts as online when its last heartbeat is at most this old (Orbit's `FreshSeconds`).
pub const ONLINE_WINDOW_SECS: i64 = 15;

/// Roles a node can hold.
pub const ROLES: &[&str] = &[
    "gateway",
    "app-dev",
    "app-prod",
    "database",
    "websocket",
    "vpn",
    "ingress",
];

/// Whether `role` is one of [`ROLES`].
pub fn is_role(role: &str) -> bool {
    ROLES.contains(&role)
}

/// Unordered role pairs that cannot share a node, ported from Orbit's `RoleRegistry`.
pub const ROLE_CONFLICT_PAIRS: &[(&str, &str)] = &[
    ("gateway", "app-dev"),
    ("gateway", "app-prod"),
    ("gateway", "database"),
    ("gateway", "ingress"),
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

/// Roles that at most one node in the fleet may hold, ported from Orbit's `RoleRegistry`
/// (`singleton: true`). `ingress` is per-Cluster in Orbit rather than fleet-wide; Omega has no
/// Clusters yet.
pub const SINGLETON_ROLES: &[&str] = &["gateway", "vpn", "websocket"];

/// Whether `role` is a fleet-wide singleton role.
#[must_use]
pub fn is_singleton_role(role: &str) -> bool {
    SINGLETON_ROLES.contains(&role)
}

/// Roles protected from generic add/remove/relocate after enrollment, ported from Orbit's
/// `RoleRegistry` (`mutable: false`). `vpn` is assigned during `node:add` enrollment.
pub const IMMUTABLE_ROLES: &[&str] = &["vpn"];

/// Whether `role` is a known role that may be added or removed after enrollment via generic role
/// endpoints.
#[must_use]
pub fn is_mutable_role(role: &str) -> bool {
    is_role(role) && !IMMUTABLE_ROLES.contains(&role)
}

/// The waits of a production release's `instance.release_environment` on the agent. The Gateway budgets the action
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

/// Action kinds the Gateway sends to an agent.
/// The limits every wait of a database action stays within on the agent. The Gateway budgets each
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
    /// Valkey's wait for reloaded ACL users to answer after a restart.
    pub const VALKEY_ACL_SETTLE: Duration = Duration::from_secs(12);
    /// The wait for an import's load thread to start or refuse.
    pub const IMPORT_START: Duration = Duration::from_secs(20);
}

/// Optional order inputs an agent added to an action it already carried out (Orbit's capability report `features`).
/// Each agent names the ones it takes in its heartbeat ([`Heartbeat::features`]). An agent refuses an order with a
/// field it does not know, so the Gateway sends such a field only when its value differs from what the agent does
/// without it, and only to an agent that names the feature. Without the feature the Gateway does the older thing, or
/// refuses the order with `node.agent_outdated` where there is none.
pub mod feature {
    /// `instance.wake` `hold_marker`: wake and keep the asleep marker.
    pub const WAKE_HOLD_MARKER: &str = "instance.wake.hold_marker";
    /// `instance.wake` `address`: reserve the recorded address on the NIC before a boot.
    pub const WAKE_ADDRESS: &str = "instance.wake.address";
    /// `instance.sleep` `route: false`: skip the wake-handler check for an Instance without a wake site.
    pub const SLEEP_ROUTE: &str = "instance.sleep.route";
    /// `instance.sleep` `address`: reserve the recorded address on the NIC before the sleep.
    pub const SLEEP_ADDRESS: &str = "instance.sleep.address";
    /// `node.converge` `database_servers`: the node's database servers and their status.
    pub const CONVERGE_DATABASE_SERVERS: &str = "node.converge.database_servers";
    /// `node.converge` `instances`: pin each running development container's NIC to its recorded address.
    pub const CONVERGE_INSTANCES: &str = "node.converge.instances";
    /// `instance.sync_environment` `remove`: drop lines Orbit wrote, by fingerprint.
    pub const SYNC_ENVIRONMENT_REMOVE: &str = "instance.sync_environment.remove";
    /// `instance.transfer_import` `web`: rewrite the web server's files for the destination's bridge.
    pub const TRANSFER_IMPORT_WEB: &str = "instance.transfer_import.web";
    /// `instance.logs` and log streams `flavor: "production"`: read a production Instance's live release log.
    pub const LOGS_FLAVOR: &str = "instance.logs.flavor";
    /// A Tool's dependent Process with `flavor: "production"`: check it in a live production release.
    pub const DEPENDENT_FLAVOR: &str = "tool.dependent.flavor";
    /// `process.create` `unset_environment`: systemd's `UnsetEnvironment=` for the unit.
    pub const PROCESS_UNSET_ENVIRONMENT: &str = "process.create.unset_environment";
    /// A docker `process.update` `previous_health_check`: verify a restored container with its own check.
    pub const DOCKER_PREVIOUS_HEALTH_CHECK: &str = "process.docker.previous_health_check";

    /// Objects through the node's own buckets ([`crate::object`]): `instance.transfer_export` takes `bucket`, its
    /// out-bucket; `instance.transfer_import`, a `seed_archive` and a database dump are read through the Gateway's
    /// object relay.
    pub const OBJECT_NODE_BUCKETS: &str = "object.node_buckets";

    /// Every feature this build of the agent takes.
    pub const ALL: &[&str] = &[
        WAKE_HOLD_MARKER,
        WAKE_ADDRESS,
        SLEEP_ROUTE,
        SLEEP_ADDRESS,
        CONVERGE_DATABASE_SERVERS,
        CONVERGE_INSTANCES,
        SYNC_ENVIRONMENT_REMOVE,
        TRANSFER_IMPORT_WEB,
        LOGS_FLAVOR,
        DEPENDENT_FLAVOR,
        PROCESS_UNSET_ENVIRONMENT,
        DOCKER_PREVIOUS_HEALTH_CHECK,
        OBJECT_NODE_BUCKETS,
    ];
}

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
    /// and the node's fresh state digest.
    pub const NODE_CONVERGE: &str = "node.converge";
    /// Params `{"sites": [{"id", "domain", "publication", "upstream", "vite_upstream"?, "wake"?, "tls"?,
    /// "router_sources"?}], "certificates"?: [{"domain", "certificate"}]}`: every Route the node's Caddy serves. The
    /// agent installs the certificates, writes one site file per Route, validates, swaps and reloads. A site with
    /// `"vite_upstream"` proxies `/__orbit/vite` and `/__orbit/vite/*` to the Instance's dev server; a site with
    /// `"tls": "orbit"` serves its Gateway-signed certificate; with `router_sources` it answers only the Cluster Router.
    pub const ROUTE_CADDY_CONVERGE: &str = "route.caddy_converge";
    /// Params `{"domains"}`. Makes each domain's key once (it never leaves the node) and answers
    /// `{"requests": [{"domain", "csr"}]}` for the Gateway to sign with the Orbit CA.
    pub const TLS_CERTIFICATE_REQUEST: &str = "tls.certificate_request";
    /// No params. Installs Caddy on a Cluster Router candidate, as the roles do.
    pub const CLUSTER_ROUTER_PREPARE: &str = "cluster.router_prepare";
    /// Params `{"cluster_id", "root_ca", "sources", "sites": [{"id", "domain", "upstreams", "forward_suffix"?}],
    /// "certificates"}`. The Router serves exactly these Cluster Routes, forwarding each over HTTPS to its members; only
    /// `sources` (the members) reach them. `cluster:activate` and `:deactivate` send it with every site, or none.
    pub const CLUSTER_ROUTER_PUBLISH: &str = "cluster.router_publish";
    /// Params `{"probes": [{"domain", "address"}]}`. From the Router, a TLS handshake with each address that must
    /// present a certificate the Orbit root accepts for the domain.
    pub const CLUSTER_ROUTER_PROBE: &str = "cluster.router_probe";
    /// No params. Removes every Router site and the certificates no Route of the node still serves.
    pub const CLUSTER_ROUTER_WITHDRAW: &str = "cluster.router_withdraw";
    /// Params `{"unit"?}`. Read only: the node's own Caddy (unit, Caddyfile split into preamble and sites, the
    /// certificates in its storage) before or after Orbit adopted it.
    pub const CADDY_ADOPT_INSPECT: &str = "caddy.adopt_inspect";
    /// Params `{"sha256", "unit"?}`. Backs up the node's own Caddy and adopts it: each site into its own file, the same
    /// configuration (checked with `caddy adapt`), one validated reload, the same served certificates.
    pub const CADDY_ADOPT: &str = "caddy.adopt";
    /// Params `{"sites": [{"name", "text"}], "mark"?}`. The node serves exactly these adopted sites, in one reload.
    pub const CADDY_ADOPTED_PUBLISH: &str = "caddy.adopted_publish";
    /// Params `{"backup"}`. Puts the backed-up Caddyfile back in one validated reload and ends the adoption.
    pub const CADDY_ADOPT_RESTORE: &str = "caddy.adopt_restore";
    /// Params `{"driver", "slug", "tag", "port", "address", "password", ...}`. Runs a managed PostgreSQL, MySQL or Valkey server.
    pub const DATABASE_SERVER_CREATE: &str = "database_server.create";
    /// Params `{"driver", "slug", ...}`. Creates a database and its owner (SQL) or ACL user (Valkey).
    pub const DATABASE_CREATE: &str = "database.create";
    /// Params `{"driver", "address", "port", "root_password", "database", "username", "password", "attempt"}`.
    /// Proves ownership of an existing SQL database and plain login on a managed server without re-creating it,
    /// refuses foreign or elevated roles, and tags the owner role with `attempt`.
    pub const DATABASE_REGISTER: &str = "database.register";
    /// Params `{"driver", "address", "port", "root_password", "owner", "databases", "attempt"}`.
    /// Resets one or more databases in a connection's recorded test pool so they are clean for the next test run.
    pub const DATABASE_TEST_CLEAN: &str = "database.test_clean";
    /// Params `{"driver", "database", "users", ...}`. Drops a database and its logins (SQL) or ACL user (Valkey).
    pub const DATABASE_DESTROY: &str = "database.destroy";
    /// Params `{"driver", "database", "owner", "username", "password", "read_only", "replication"}`.
    pub const DATABASE_USER_CREATE: &str = "database_user.create";
    /// Params `{"driver", "slug"}`. Removes the server container; its data volume stays.
    pub const DATABASE_SERVER_DESTROY: &str = "database_server.destroy";
    /// Params `{"slug", "address", "port", "password", "default_open", "users"}`. Closes a Valkey server's default user to require its password.
    pub const DATABASE_SERVER_CLOSE: &str = "database_server.close";
    /// Params `{"import", "address", "database", "username", "password", "dump": {"bucket", "name", "size", "sha256"}}`.
    /// Starts loading a PostgreSQL dump from the JetStream object store into an empty database, as its owner.
    /// Answers `{"state": "loading"}`, or `{"state": "finished", "result"}` for a refusal before the load.
    pub const DATABASE_IMPORT: &str = "database.import";
    /// Params `{"import"}`. Answers `{"state": "running" | "finished" | "lost", "result"?}` for one import.
    pub const DATABASE_IMPORT_READ: &str = "database.import_read";
    /// Params `{"mode": "query" | "tables" | "schema" | "describe", "address", "database", "username", "password", "sql"?,
    /// "table"?}`. One bounded read-only read as the connection's login, in Orbit's result shape.
    pub const DATABASE_READ: &str = "database.read";
    /// Params `{"address", "database", "username", "password", "sql"}`. One statement as the connection's login; answers
    /// `{"row_count", "truncated"}`.
    pub const DATABASE_WRITE: &str = "database.write";
    /// Params `{"snapshot", "check": {"app_id", "key", "secret", "previous_secret"}}`. Publishes the registry with an
    /// app's new secret and checks that Reverb takes the new secret and refuses the previous one.
    pub const WEBSOCKET_APP_ROTATE: &str = "websocket.app_rotate";
    /// No params. The boot and report the node's Reverb last gave (`websocket:runtime:boot` and `:report`).
    pub const WEBSOCKET_RUNTIME_READ: &str = "websocket.runtime_read";
    /// Params `{"snapshot", "check": {"app_id", "key", "secret", "present"} | null, "listener"}`. Publishes the
    /// websocket registry to Reverb and checks that Reverb serves (or dropped) the app; with no check, that Reverb
    /// reports the snapshot's revision.
    pub const WEBSOCKET_REGISTRY_APPLY: &str = "websocket.registry_apply";
    /// One whole action: the Instance's container (from the Instance image, or a copy of its default's seed `source`),
    /// its branch checked out, its `.env`, the Project's setup steps, its Process units, FrankenPHP and the Processes
    /// started, its Conn Server (`conn`), and for a default its seed `seed-<commit>`. Each phase skips what is already there, so a resent order
    /// continues where an earlier run stopped. Progress names each phase; the answer holds every phase's seconds.
    /// With `mail` (`mailpit`, the default, or `project`), its `mail` phase sets up the container's mail path to the node's
    /// Mailpit and, for `mailpit`, points the stock `.env` mailer line at it.
    pub const INSTANCE_CREATE: &str = "instance.create";
    /// Params `{"instance_id", "application", "mail"}`. Sets up or repairs one Instance's use of the node's Mailpit: the
    /// node's Mailpit runs, the container's mail proxies are in place and reach it, and with `mail` `mailpit` the stock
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
    /// for the Gateway's capacity check before a production deploy.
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
    /// Params `{"instance_id"}`. Puts a running development Instance to sleep: its asleep marker first (Caddy then sends
    /// a visit to the Gateway's activation endpoint), then an Incus freeze with memory pushed to swap; a container whose
    /// memory does not fit in swap is stopped instead. Refuses while Caddy's loaded Route lacks the wake handler.
    pub const INSTANCE_SLEEP: &str = "instance.sleep";
    /// Params `{"instance_id", "web"?, "ready_seconds"?, "address"?, "hold_marker"?}`. Wakes a sleeping Instance:
    /// prefetches its swapped memory, unfreezes it (or boots a container that sleep stopped), waits for its web port,
    /// then removes the asleep marker. With `hold_marker` it waits for systemd and keeps the marker, so the Gateway can
    /// render stale Process units before a second wake of the running container releases visitors.
    pub const INSTANCE_WAKE: &str = "instance.wake";
    /// Params `{"instance_id", "github_token"}`. Puts a new token of the GitHub App in a running development Instance,
    /// where its workspace's Git and `gh` read it, as Orbit's refresher timer does.
    pub const INSTANCE_GITHUB_TOKEN: &str = "instance.github_token";
    /// Params `{"instance_ids"}`. The time of each Instance's last visit: its access log's modification time.
    pub const INSTANCE_ACTIVITY: &str = "instance.activity";
    /// Params `{"instance_id", "application", "lines"}`. The newest lines of the Instance's application log, redacted.
    pub const INSTANCE_LOGS: &str = "instance.logs";
    /// Params `{"instance_id", "transfer"}`. Wakes a sleeping container through the power path, stops it and sends its
    /// export to the transfer object store as object `transfer`. The container stays, stopped, until `instance.destroy` or `instance.transfer_restore`.
    pub const INSTANCE_TRANSFER_EXPORT: &str = "instance.transfer_export";
    /// Params `{"instance_id", "transfer", "sha256", "bytes"}`. Receives object `transfer`, checks it, imports the
    /// container, starts it and deletes the object.
    pub const INSTANCE_TRANSFER_IMPORT: &str = "instance.transfer_import";
    /// Params `{"instance_id", "transfer"}`. Wakes or starts the exported source container again through the power path
    /// and deletes the object.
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
    /// Params `{"process_id", "name", "lines"}`. The unit's newest journal entries.
    pub const PROCESS_LOGS: &str = "process.logs";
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
    /// Params `{"instance_id", "schedule_id", "lines"}`. The service's newest journal entries.
    pub const SCHEDULE_LOGS: &str = "schedule.logs";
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
    /// Params `{"instance_id", "subjects"}`. Revokes the sessions under the subjects on the Instance's Conn Server through its HTTP API, which
    /// closes their sockets at once. Answers `{"revoked", "absent"}`.
    pub const CONN_SESSION_REVOKE: &str = "conn.session_revoke";
    /// Params `{"id", "port", "protocol", "source"}`. Adds or updates one allow rule in the node's
    /// firewall table and makes the table match. Answers `{"table", "changed", "rules"}`.
    pub const FIREWALL_ALLOW: &str = "firewall.allow";
    /// Params `{"id", "port", "protocol", "source"}`. As [`FIREWALL_ALLOW`], for a deny rule.
    pub const FIREWALL_DENY: &str = "firewall.deny";
    /// Params `{"port", "protocol", "source"}`. Removes the rule with this identity. Answers
    /// `{"table", "removed", "changed", "rules"}`.
    pub const FIREWALL_REMOVE: &str = "firewall.remove";
    /// No params. The node's rules in order and the table read back. Answers
    /// `{"table", "present", "in_sync", "rules", "live"}`.
    pub const FIREWALL_LIST: &str = "firewall.list";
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
    /// No params. Each Tool Manager's installed packages, read from its state files.
    pub const TOOL_SCAN: &str = "tool.scan";
    /// No params. Each Tool Manager's state on the node and whether the agent writes its packages.
    pub const TOOL_MANAGER_LIST: &str = "tool.manager_list";
    /// Params `{"address", "listen_port", "peers": [{"name", "public_key", "address"}], "dns": {"records",
    /// "suffixes", "requesters", "overrides"}}`. On the `vpn` node: makes the WireGuard hub hold exactly these peers
    /// (live, without dropping the others) and serves the private DNS zone on the hub address.
    pub const VPN_CONVERGE: &str = "vpn.converge";
    /// Params `{"address", "hub": {"public_key", "endpoint", "allowed_ips"}, "dns": {"server", "domains", "check"?} |
    /// null}`. A node's own tunnel to the hub and its split DNS, as a phase of node converge. Makes a new key pair when
    /// the private key is missing and answers only the public key.
    pub const NODE_WIREGUARD_CONVERGE: &str = "node.wireguard_converge";

    /// Every action kind the Gateway sends to an agent.
    pub const ALL: &[&str] = &[
        PING,
        ROLE_ADD,
        ROLE_REMOVE,
        NODE_REMOVE,
        NODE_SETUP,
        NODE_CONVERGE,
        ROUTE_CADDY_CONVERGE,
        TLS_CERTIFICATE_REQUEST,
        CLUSTER_ROUTER_PREPARE,
        CLUSTER_ROUTER_PUBLISH,
        CLUSTER_ROUTER_PROBE,
        CLUSTER_ROUTER_WITHDRAW,
        CADDY_ADOPT_INSPECT,
        CADDY_ADOPT,
        CADDY_ADOPTED_PUBLISH,
        CADDY_ADOPT_RESTORE,
        DATABASE_SERVER_CREATE,
        DATABASE_CREATE,
        DATABASE_REGISTER,
        DATABASE_TEST_CLEAN,
        DATABASE_DESTROY,
        DATABASE_USER_CREATE,
        DATABASE_SERVER_DESTROY,
        DATABASE_SERVER_CLOSE,
        DATABASE_IMPORT,
        DATABASE_IMPORT_READ,
        DATABASE_READ,
        DATABASE_WRITE,
        WEBSOCKET_APP_ROTATE,
        WEBSOCKET_RUNTIME_READ,
        WEBSOCKET_REGISTRY_APPLY,
        INSTANCE_CREATE,
        INSTANCE_MAILPIT_SETUP,
        INSTANCE_DEPLOY,
        INSTANCE_DESTROY,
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
        INSTANCE_WAKE,
        INSTANCE_GITHUB_TOKEN,
        INSTANCE_ACTIVITY,
        INSTANCE_LOGS,
        INSTANCE_TRANSFER_EXPORT,
        INSTANCE_TRANSFER_IMPORT,
        INSTANCE_TRANSFER_RESTORE,
        LOG_STREAMS_APPLY,
        PROCESS_START,
        PROCESS_STOP,
        PROCESS_RESTART,
        PROCESS_DESTROY,
        PROCESS_LOGS,
        PROCESS_INSTALL_INSTANCE_DEFINITIONS,
        SCHEDULE_CREATE,
        SCHEDULE_ENABLE,
        SCHEDULE_DISABLE,
        SCHEDULE_RUN,
        SCHEDULE_DESTROY,
        SCHEDULE_LOGS,
        SCHEDULE_INSTALL_INSTANCE_DEFINITIONS,
        INSTANCE_CONNECTION_ENVIRONMENT,
        INSTANCE_SYNC_ENVIRONMENT,
        CONN_SESSION_ISSUE,
        CONN_SESSION_REVOKE,
        FIREWALL_ALLOW,
        FIREWALL_DENY,
        FIREWALL_REMOVE,
        FIREWALL_LIST,
        TOOL_INSTALL,
        TOOL_UPDATE,
        TOOL_REMOVE,
        TOOL_CONVERGE,
        TOOL_APT_REPOSITORY_ADD,
        TOOL_APT_REPOSITORY_REMOVE,
        TOOL_SCAN,
        TOOL_MANAGER_LIST,
        VPN_CONVERGE,
        NODE_WIREGUARD_CONVERGE,
    ];
}

/// The systemd unit the agent runs as when `ORBIT_AGENT_UNIT` is unset.
pub const DEFAULT_AGENT_UNIT: &str = "orbit-agent.service";

/// NATS subjects. Each takes the configured subject prefix.
pub mod subject {
    /// `<prefix>.agent.<node>.heartbeat`
    pub fn heartbeat(prefix: &str, node: &str) -> String {
        format!("{prefix}.agent.{node}.heartbeat")
    }

    /// `_INBOX.<node>`: the inbox prefix of the node's agent. Its replies (JetStream acks, pulled
    /// orders) arrive under it, and its NATS user may subscribe to nothing else.
    pub fn inbox(node: &str) -> String {
        format!("_INBOX.{node}")
    }

    /// `<prefix>.events.<type>`: one record event, such as `omega.events.instance.updated`. Only the Gateway publishes
    /// here; API clients subscribe to [`events_all`].
    pub fn events(prefix: &str, event_type: &str) -> String {
        format!("{prefix}.events.{event_type}")
    }

    /// Wildcard that matches every record event.
    pub fn events_all(prefix: &str) -> String {
        format!("{prefix}.events.>")
    }

    /// Wildcard that matches every node's heartbeat.
    pub fn heartbeat_all(prefix: &str) -> String {
        format!("{prefix}.agent.*.heartbeat")
    }

    /// `<prefix>.agent.<node>.state`: the observer's [`crate::state::NodeState`].
    pub fn state(prefix: &str, node: &str) -> String {
        format!("{prefix}.agent.{node}.state")
    }

    /// Wildcard that matches every node's state.
    pub fn state_all(prefix: &str) -> String {
        format!("{prefix}.agent.*.state")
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

    /// `<prefix>.agent.<node>.websocket_runtime`: the node's Reverb runtime after each accepted boot or report.
    pub fn websocket_runtime(prefix: &str, node: &str) -> String {
        format!("{prefix}.agent.{node}.websocket_runtime")
    }

    /// Wildcard that matches every node's websocket runtime.
    pub fn websocket_runtime_all(prefix: &str) -> String {
        format!("{prefix}.agent.*.websocket_runtime")
    }

    /// `<prefix>.agent.<node>.schedule_runs`: one [`super::ScheduleRun`] request per ended Schedule run. The Gateway
    /// answers [`super::ScheduleRunReply`] once it holds the run; until then the node keeps the run and sends it again.
    pub fn schedule_runs(prefix: &str, node: &str) -> String {
        format!("{prefix}.agent.{node}.schedule_runs")
    }

    /// Wildcard that matches every node's Schedule runs.
    pub fn schedule_runs_all(prefix: &str) -> String {
        format!("{prefix}.agent.*.schedule_runs")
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

    /// `<prefix>.agent.<node>.object`: the node's requests to the Gateway's object relay, one
    /// [`super::object::ReadRequest`] each. The Gateway answers only on the node's own inbox.
    pub fn object_read(prefix: &str, node: &str) -> String {
        format!("{prefix}.agent.{node}.object")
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

    /// The receipts stream: work queue, kept until the Gateway acknowledges each receipt.
    pub fn receipts(prefix: &str) -> String {
        name(prefix, "RECEIPTS")
    }

    /// The durable consumer one node's agent pulls its orders from.
    pub fn node_consumer(node: &str) -> String {
        format!("node-{node}")
    }

    /// The durable consumer the Gateway reads every receipt from.
    pub const GATEWAY_RECEIPTS: &str = "gateway-receipts";
}

/// One whole action for one node, as the Gateway publishes it on the orders stream. The id is the
/// order's identity everywhere: the JetStream message id, the agent's journal key and the receipt's
/// `order`. The same Operation step always has the same id, so a resent order is answered from the
/// agent's journal and never runs twice.
///
/// The params are never in the clear: `sealed` is a box only the node's seal key opens, bound to
/// the id, kind, node and expiry ([`Order::sealed`], [`Order::open`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Order {
    pub id: String,
    pub kind: String,
    /// The params, sealed to the node's public seal key (base64).
    pub sealed: String,
    /// The agent refuses the order after this time: the Gateway no longer waits for it.
    pub expires_at: DateTime<Utc>,
}

/// The agent's answer to one order, on the receipts stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Receipt {
    pub order: String,
    pub result: ActionResult,
}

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

/// One ended run of a Schedule's service, read from its Instance's container. It replaces the old agent's
/// `POST /schedules/{id}/complete`. Values never hold the command or its output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduleRun {
    pub instance_id: u64,
    pub schedule_id: String,
    /// When the service stopped, by the container's clock.
    pub finished_at: DateTime<Utc>,
    pub status: ScheduleRunStatus,
    /// systemd's `SERVICE_RESULT`: `success`, `exit-code`, `signal`, `timeout`, `core-dump`, ...
    pub result: String,
    /// The command's exit status when it exited; `None` when a signal or the timeout ended it.
    pub exit_code: Option<i32>,
    /// The timer after the run: `enabled` when it is enabled and active, else `disabled`.
    pub timer_state: String,
}

/// The Gateway's answer to a [`ScheduleRun`]: `ok` once the run is recorded or needs no record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScheduleRunReply {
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
    /// The public half of the node's seal key (base64 X25519). The Gateway records the first one it
    /// gets and seals every order's params to it.
    pub seal_key: String,
    /// The optional order inputs this agent takes ([`feature`]). An agent that names none takes none of them.
    #[serde(default)]
    pub features: Vec<String>,
}

/// How the last swap of the agent Tool went. The swap writes it; every heartbeat carries it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InstallRecord {
    /// The `install_id` the agent Tool's install or update answered with.
    pub id: Uuid,
    pub version: String,
    pub previous: String,
    pub outcome: InstallOutcome,
    /// `"<code>: <summary>"` when the outcome is not `installed`.
    #[serde(default)]
    pub error: Option<String>,
    pub at: DateTime<Utc>,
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
}

impl ActionResult {
    pub fn success(id: Uuid, output: serde_json::Value) -> Self {
        Self {
            id,
            ok: true,
            output,
            error: None,
        }
    }

    pub fn failure(id: Uuid, error: impl Into<String>) -> Self {
        Self {
            id,
            ok: false,
            output: serde_json::Value::Null,
            error: Some(error.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
        for ok in ["orbit", "orbit-omega", "o1"] {
            assert!(is_name_prefix(ok), "{ok}");
        }
        for bad in [
            "",
            "Orbit",
            "1orbit",
            "orbit_omega",
            "orbit.omega",
            &"a".repeat(27),
        ] {
            assert!(!is_name_prefix(bad), "{bad:?}");
        }
    }

    #[test]
    fn subjects() {
        let p = DEFAULT_SUBJECT_PREFIX;
        assert_eq!(
            subject::heartbeat(p, "local"),
            "orbit.agent.local.heartbeat"
        );
        assert_eq!(subject::heartbeat_all(p), "orbit.agent.*.heartbeat");
        assert_eq!(subject::state(p, "local"), "orbit.agent.local.state");
        assert_eq!(subject::state_all(p), "orbit.agent.*.state");
        assert_eq!(subject::orders(p, "local"), "orbit.agent.local.orders");
        assert_eq!(
            subject::receipts("next", "local"),
            "next.agent.local.receipts"
        );
        assert_eq!(subject::receipts_all(p), "orbit.agent.*.receipts");
        assert_eq!(
            subject::receipt_node("omega", "omega.agent.beast.receipts"),
            Some("beast")
        );
        assert_eq!(
            subject::receipt_node("omega", "omega.agent.beast.orders"),
            None
        );
        assert_eq!(
            subject::receipt_node("omega", "orbit.agent.beast.receipts"),
            None
        );
        assert_eq!(stream::orders("orbit-omega"), "ORBIT_OMEGA_ORDERS");
        assert_eq!(stream::receipts(p), "ORBIT_RECEIPTS");
        assert!(is_order_id("4c1f-0a.3"));
        assert!(!is_order_id("../etc"));
        assert!(!is_order_id(""));
        assert_eq!(
            subject::websocket_runtime("omega", "beast"),
            "omega.agent.beast.websocket_runtime"
        );
        assert_eq!(
            subject::websocket_runtime_all(p),
            "orbit.agent.*.websocket_runtime"
        );
        assert_eq!(
            subject::log_stream("omega", "beast", "3f9c2a6b0d1e4f5a8b7c6d5e4f3a2b1c"),
            "omega.logs.beast.3f9c2a6b0d1e4f5a8b7c6d5e4f3a2b1c"
        );
        assert_eq!(
            subject::object_read("omega", "beast"),
            "omega.agent.beast.object"
        );
        assert_eq!(subject::object_read_all("omega"), "omega.agent.*.object");
        assert_eq!(
            subject::object_read_node("omega", "omega.agent.beast.object"),
            Some("beast")
        );
        assert_eq!(
            subject::object_read_node("omega", "omega.agent.a.b.object"),
            None
        );
        assert_eq!(subject::inbox("beast"), "_INBOX.beast");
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
        assert_eq!(action::SCHEDULE_LOGS, "schedule.logs");
        assert_eq!(
            action::SCHEDULE_INSTALL_INSTANCE_DEFINITIONS,
            "schedule.install_instance_definitions"
        );
    }

    #[test]
    fn instance_mailpit_setup_kind() {
        assert_eq!(action::INSTANCE_MAILPIT_SETUP, "instance.mailpit_setup");
    }

    #[test]
    fn cluster_router_kinds() {
        assert_eq!(action::TLS_CERTIFICATE_REQUEST, "tls.certificate_request");
        assert_eq!(action::CLUSTER_ROUTER_PREPARE, "cluster.router_prepare");
        assert_eq!(action::CLUSTER_ROUTER_PUBLISH, "cluster.router_publish");
        assert_eq!(action::CLUSTER_ROUTER_PROBE, "cluster.router_probe");
        assert_eq!(action::CLUSTER_ROUTER_WITHDRAW, "cluster.router_withdraw");
    }

    #[test]
    fn roles() {
        assert!(is_role("app-dev"));
        assert!(is_role("vpn"));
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
        }
        for (a, b) in [
            ("app-prod", "database"),
            ("app-prod", "ingress"),
            ("app-prod", "vpn"),
            ("app-dev", "database"),
            ("app-dev", "vpn"),
            ("gateway", "vpn"),
            ("gateway", "websocket"),
            ("ingress", "vpn"),
        ] {
            assert!(!roles_conflict(a, b), "unexpected conflict for ({a}, {b})");
            assert!(!roles_conflict(b, a), "unexpected conflict for ({b}, {a})");
        }
    }

    #[test]
    fn singleton_roles_match_orbit_registry() {
        for &role in SINGLETON_ROLES {
            assert!(is_role(role), "unknown role {role} in SINGLETON_ROLES");
            assert!(is_singleton_role(role));
        }
        for role in ["gateway", "vpn", "websocket"] {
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
        assert!(!is_mutable_role("unknown"));
        for role in [
            "gateway",
            "app-dev",
            "app-prod",
            "database",
            "websocket",
            "ingress",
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
                error: Some("agent.health_check_failed: no heartbeat".into()),
                at: Utc::now(),
            }),
            seal_key: seal::SealKey::generate().public(),
            features: feature::ALL.iter().map(|f| (*f).to_owned()).collect(),
        };
        let back: Heartbeat = serde_json::from_slice(&serde_json::to_vec(&hb).unwrap()).unwrap();
        assert_eq!(hb, back);
        let wire = serde_json::to_value(&hb).unwrap();
        assert_eq!(wire["install"]["outcome"], "rolled_back");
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
        // An agent from before the features names none: it takes no optional input added later.
        assert!(hb.features.is_empty());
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
            "/etc/orbit/gateway.env",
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
