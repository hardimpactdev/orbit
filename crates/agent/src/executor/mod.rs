//! Carries out the orders the Hub sends on `<prefix>.agent.<node>.orders` ([`bus`]) and answers its calls on
//! `<prefix>.agent.<node>.rpc` ([`calls`]).
//!
//! To add an action: write one `fn(&Context, &Value) -> Result<Value, String>` in an
//! action module and add one arm to `dispatch`.

pub(crate) mod accounts;
pub mod bulk;
pub mod bus;
mod cadvisor;
pub mod calls;
mod cancellation;
mod converge;
mod database;
pub mod firewall;
pub(crate) mod hub_switch;
pub(crate) mod instance;
mod instance_lock;
pub(crate) use crate::journal;
pub mod logs;
mod message;
mod metrics;
pub mod node_remove;
pub(crate) mod node_setup;
mod ping;
mod pki;
pub mod processes;
pub mod progress;
pub(crate) mod providers;
pub(crate) mod role;
pub mod roles;
mod route;
pub mod scaleset;
pub mod schedules;
pub mod storage;
pub mod terminal;
pub mod tools;
pub mod vpn;
mod websocket;

use chrono::{DateTime, Utc};
use orbit_proto::{ActionError, ActionRequest, ActionResult, action, phases::Phases};
use serde_json::Value;

use crate::orders::finalize;
pub(crate) use accounts::gid as group_id;
use orbit_agent::Uplink;

/// The way to the Hub and the runtime that drives it from blocking actions.
#[derive(Clone)]
pub struct Link {
    /// What an order uses until it ends: the connection that brought it. Everything else goes the agent's own way.
    pub uplink: Uplink,
    /// The agent's own way, for what outlives an order.
    pub agent: Uplink,
    pub runtime: tokio::runtime::Handle,
}

impl Link {
    /// The agent's own way, which `uplink` is. Call it within the runtime.
    pub fn new(uplink: Uplink) -> Self {
        Self {
            agent: uplink.clone(),
            uplink,
            runtime: tokio::runtime::Handle::current(),
        }
    }

    /// The connection to the broker, for what only that carries.
    pub fn nats(&self) -> Result<async_nats::Client, String> {
        self.uplink.nats().ok_or_else(no_nats)
    }
}

fn no_nats() -> String {
    "NATS is not available on this agent".into()
}

/// What an action may need to know about the agent.
#[derive(Clone)]
pub struct Context {
    pub started_at: DateTime<Utc>,
    /// Who the node is on the wire: its identity, or its name while the agent has none ([`crate::identity`]).
    pub node: String,
    /// Keys the digests the agent reports (see [`crate::observer::state`]).
    pub session_key: crate::observer::state::SessionKey,
    /// The systemd unit the agent runs as (`ORBIT_AGENT_UNIT`).
    pub agent_unit: String,
    /// The file holding this node's NATS nkey seed (`ORBIT_NATS_CREDENTIALS`).
    pub nats_credentials: std::path::PathBuf,
    /// The NATS broker in effect, which a staged hub switch starts from, and the agent's connection there.
    pub broker: hub_switch::Broker,
    /// The results journal folder (`ORBIT_AGENT_JOURNAL`, or `<state>/journal`).
    pub journal_dir: std::path::PathBuf,
    /// Names, ports and folders the role steps use.
    pub roles: roles::Settings,
    /// None only in tests.
    pub link: Option<Link>,
    /// The NATS subject prefix (`ORBIT_SUBJECT_PREFIX`), which also names this node's object buckets.
    pub subject_prefix: String,
    /// Host forwarding is enabled and app-dev is installed.
    pub model_forwarding: tokio::sync::watch::Sender<bool>,
    /// The AI router with this node's key, and the Instance credentials it admits for it.
    pub model_access: std::sync::Arc<orbit_ai_forwarder::Access>,
    /// Enables the registry subscription after the websocket listener comes up.
    pub websocket_enabled: tokio::sync::watch::Sender<bool>,
    /// Whether the registry observer has installed a fresh snapshot for Reverb.
    pub websocket_ready: tokio::sync::watch::Receiver<bool>,
    /// Wakes delivery when a Schedule run reaches the durable queue.
    pub schedule_runs_queued: std::sync::Arc<tokio::sync::Notify>,
    /// The node's live log streams.
    pub logs: logs::Hub,
    /// The orders running now; background host changes hold it so the agent's own restart waits
    /// for them ([`bus::Running::hold`]).
    pub running: bus::Running,
    /// Node hibernation settings (`ORBIT_HIBERNATION_*`) honored by automatic default sleep and idle sweeps.
    pub hibernation: crate::wake::idle::Settings,
    /// Shared recent active-use tracker (visit wakes, explicit wakes, and observed Caddy HTTP growth).
    pub recent_use: std::sync::Arc<crate::wake::idle::RecentUse>,
    /// What visitors ask of this node's Routes, from the looks at Caddy's counters that idle sleep makes too.
    pub route_requests: std::sync::Arc<crate::route_requests::RouteRequests>,
    /// Containers whose Conn Server restart was deferred due to active turns, swept
    /// lazily once idle.
    pub deferred_conn_servers: std::sync::Arc<orbit_agent::conn_guest::DeferredConnServerSet>,
    /// Wakes the event-driven WireGuard LAN peer controller after `node.wireguard_converge`.
    pub lan_peers_trigger: std::sync::Arc<tokio::sync::Notify>,
    /// The Hub's public key this node pinned. The observer reports it.
    pub hub_key: orbit_agent::lane::HubKey,
    /// The Hub's HTTP origin this node keeps. The observer reports it.
    pub hub_origin: orbit_agent::bus::HubOrigin,
    /// This node's end of the bulk lane.
    pub lane: Option<std::sync::Arc<orbit_agent::lane::Lane>>,
    /// The Remote Control Terminal. The bus connection's events reach it before anything else.
    pub terminal: std::sync::Arc<terminal::Terminal>,
    /// The task facts of the Hub, while this node runs Metrics.
    pub task_insights: std::sync::Arc<orbit_agent::task_insights::Store>,
    /// The public advisories, while this node runs Metrics.
    pub advisories: std::sync::Arc<orbit_agent::advisories::Store>,
}

/// Where [`Context::advisories`] is in the agent's `state` folder, and where its feeds come from.
pub(crate) fn advisories(state: &str) -> std::sync::Arc<orbit_agent::advisories::Store> {
    let origin = std::env::var("ORBIT_ADVISORY_FEEDS_URL")
        .unwrap_or_else(|_| orbit_agent::advisories::ORIGIN.to_owned());
    std::sync::Arc::new(orbit_agent::advisories::Store::at(
        std::path::Path::new(state).join("advisories"),
        &origin,
    ))
}

/// Where [`Context::task_insights`] is in the agent's `state` folder.
pub(crate) fn task_insights(state: &str) -> std::sync::Arc<orbit_agent::task_insights::Store> {
    let path = std::path::Path::new(state).join("task-insights.jsonl");
    std::sync::Arc::new(orbit_agent::task_insights::Store::at(path))
}

impl Context {
    /// The context of the orders that `uplink` brings. Everything but the connection is the agent's.
    pub fn over(&self, uplink: Uplink) -> Self {
        Self {
            link: self.link.clone().map(|link| Link { uplink, ..link }),
            ..self.clone()
        }
    }

    pub fn link(&self) -> Result<&Link, String> {
        self.link.as_ref().ok_or_else(no_nats)
    }
}

/// Runs one action by its kind, taking ownership of `req` so secret-bearing JSON params (such as
/// `ci.scaleset_run`'s one-use `jit_config`) are zeroized before long-running execution begins.
pub(crate) fn dispatch_owned(ctx: &Context, mut req: ActionRequest) -> ActionResult {
    if req.kind == action::CI_SCALESET_RUN {
        let result = scaleset::run_owned_action(ctx, req.id, &mut req.params);
        orbit_proto::seal::zeroize_value(&mut req.params);
        return result;
    }
    let result = dispatch(ctx, &req);
    orbit_proto::seal::zeroize_value(&mut req.params);
    result
}

/// Runs one action by its kind.
pub fn dispatch(ctx: &Context, req: &ActionRequest) -> ActionResult {
    if req.kind == action::CI_SCALESET_RUN {
        return scaleset::run_action(ctx, req.id, &req.params);
    }
    let create = req.kind == action::INSTANCE_CREATE;
    let _span = create.then(|| {
        tracing::info_span!("create", instance = req.params["instance_id"].as_u64()).entered()
    });
    let phases = Phases::default();
    let _instance = phases.time("lock", || {
        instance_lock::instance_of(&req.kind, &req.params).map(instance_lock::hold)
    });
    let _process = processes::Change::of(&req.kind, &req.params);
    let mut result = match req.kind.as_str() {
        action::INSTANCE_CHECK => instance::check::run(ctx, &req.params),
        action::INSTANCE_EXEC => instance::exec::run(ctx, &req.params),
        action::INSTANCE_TASK_EXPORT => instance::publish::export(ctx, &req.params),
        action::INSTANCE_TASK_VERIFY => instance::publish::verify(ctx, &req.params),
        action::INSTANCE_TASK_SYNC => instance::publish::sync_head(ctx, &req.params),
        action::INSTANCE_TASK_MERGE_BASE => instance::publish::fetch_merge_base(ctx, &req.params),
        action::BULK_OFFER => bulk::offer(ctx, &req.params),
        action::BULK_FETCH => bulk::fetch(ctx, &req.params),
        action::BULK_RELEASE => bulk::release(ctx, &req.params),
        action::PING => ping::ping(ctx, &req.params).map_err(ActionError::from),
        action::ROLE_ADD => role::add(ctx, &req.params),
        action::ROLE_REMOVE => role::remove(ctx, &req.params),
        action::NODE_REMOVE => {
            node_remove::node_remove(ctx, &req.params).map_err(ActionError::from)
        }
        action::NODE_SETUP => node_setup::node_setup(ctx, &req.params).map_err(ActionError::from),
        action::NODE_APT_UPGRADE => {
            crate::host_maintenance::upgrade(&req.params).map_err(ActionError::from)
        }
        action::NODE_CONVERGE => converge::converge(ctx, &req.params),
        action::CONN_MESSAGE => message::send(ctx, &req.params),
        action::PKI_RENEW => pki::renew(ctx, &req.params).map_err(ActionError::from),
        action::CLUSTER_ROUTER_PREPARE => pki::prepare(ctx, &req.params).map_err(ActionError::from),
        action::CLUSTER_CADDY_CONFIGURE => {
            route::configure_cluster(ctx, &req.params).map_err(ActionError::from)
        }
        action::CLUSTER_ROUTER_PROBE => route::probe_cluster(ctx, &req.params),
        action::METRICS_EXPORTER_CONVERGE => metrics::converge(ctx, &req.params),
        action::METRICS_EXPORTER_REMOVE => metrics::remove(ctx, &req.params),
        action::METRICS_CADVISOR_CONVERGE => cadvisor::converge(ctx, &req.params),
        action::METRICS_CADVISOR_REMOVE => cadvisor::remove(ctx),
        action::METRICS_CADDY_CONFIGURE => metrics::configure_caddy(ctx, &req.params),
        action::ROUTE_CADDY_CONVERGE => {
            route::converge(ctx, &req.params).map_err(ActionError::from)
        }
        action::ROUTE_CADDY_CHANGE => route::change(ctx, &req.params).map_err(ActionError::from),
        action::ROUTE_CADDY_SWITCH => route::switch(ctx, &req.params).map_err(ActionError::from),
        action::ROUTE_INGRESS_WATCH => route::watch(&req.params),
        action::ROUTE_CACHE_PURGE => route::cache_purge(ctx, &req.params),
        action::DATABASE_SERVER_CREATE => {
            database::server_create(ctx, &req.params).map_err(ActionError::from)
        }
        action::DATABASE_SERVER_RESTART => {
            database::server_restart(ctx, &req.params).map_err(ActionError::from)
        }
        action::DATABASE_CREATE => {
            orbit_agent_database::create(&database::settings(ctx), &req.params)
        }
        action::DATABASE_REGISTER => {
            orbit_agent_database::register(&database::settings(ctx), &req.params)
                .map_err(ActionError::from)
        }
        action::DATABASE_TEST_CLEAN => {
            orbit_agent_database::test_clean(&database::settings(ctx), &req.params)
                .map_err(ActionError::from)
        }
        action::DATABASE_DESTROY => {
            orbit_agent_database::destroy(&database::settings(ctx), &req.params)
                .map_err(ActionError::from)
        }
        action::DATABASE_USER_CREATE => {
            orbit_agent_database::user_create(&database::settings(ctx), &req.params)
                .map_err(ActionError::from)
        }
        action::DATABASE_SERVER_DESTROY => {
            database::server_destroy(ctx, &req.params).map_err(ActionError::from)
        }
        action::DATABASE_SERVER_TRANSFER_EXPORT => bulk::require_path(&req.params).and_then(|()| {
            database::server_transfer_export(ctx, &req.params).map_err(ActionError::from)
        }),
        action::DATABASE_SERVER_TRANSFER_IMPORT => {
            database::server_transfer_import(ctx, &req.params)
                .map_err(database::transfer_import_error)
        }
        action::DATABASE_SERVER_TRANSFER_RETIRE => {
            database::server_transfer_retire(ctx, &req.params).map_err(ActionError::from)
        }
        action::DATABASE_SERVER_TRANSFER_RESTORE => {
            database::server_transfer_restore(ctx, &req.params).map_err(ActionError::from)
        }
        action::DATABASE_IMPORT => database::import(ctx, &req.params).map_err(ActionError::from),
        action::DATABASE_WRITE => database::read::write(&req.params).map_err(ActionError::from),
        action::WEBSOCKET_LISTENER => {
            websocket::listener(ctx, &req.params).map_err(ActionError::from)
        }
        action::INSTANCE_REPLICA => instance::replicate(ctx, &req.params),
        action::INSTANCE_CREATE => instance::create(ctx, &req.params),
        action::INSTANCE_DEPLOY => instance::deploy(ctx, &req.params),
        action::INSTANCE_SPLIT_WORKER_PREPARE => instance::split_worker_prepare(ctx, &req.params),
        action::INSTANCE_SPLIT_WEB_DEPLOY => instance::split_web_deploy(ctx, &req.params),
        action::INSTANCE_SPLIT_WORKER_CUTOVER => instance::split_worker_cutover(ctx, &req.params),
        action::INSTANCE_DESTROY => instance::destroy(ctx, &req.params),
        action::INSTANCE_ROLLBACK => instance::rollback(ctx, &req.params),
        action::INSTANCE_RELEASE_READ => instance::release_read(ctx, &req.params),
        action::INSTANCE_RELEASE_ENVIRONMENT => instance::release_environment(ctx, &req.params),
        action::INSTANCE_CAPACITY_READ => instance::capacity_read(ctx, &req.params),
        action::INSTANCE_SOURCE_READ => instance::source_read(ctx, &req.params),
        action::INSTANCE_SETUP => instance::setup(ctx, &req.params),
        action::PROJECT_SOURCE => {
            instance::project_source(ctx, &req.params).map_err(ActionError::from)
        }
        action::INSTANCE_MAILPIT_SETUP => instance::mailpit_setup(ctx, &req.params),
        action::INSTANCE_SLEEP => instance::sleep(ctx, &req.params),
        action::INSTANCE_SLEEP_FROZEN => instance::sleep_frozen(ctx, &req.params),
        action::INSTANCE_WAKE => instance::wake(ctx, &req.params).map_err(ActionError::from),
        action::INSTANCE_DEV_ENV => instance::dev_env(ctx, &req.params).map_err(ActionError::from),
        action::INSTANCE_LOGS => logs::instance_logs(ctx, &req.params).map_err(ActionError::from),
        action::INSTANCE_TRANSFER_EXPORT => bulk::require_path(&req.params)
            .and_then(|()| instance::transfer_export(ctx, &req.params)),
        action::INSTANCE_TRANSFER_IMPORT => instance::transfer_import(ctx, &req.params),
        action::INSTANCE_TRANSFER_PUBLISH_CONN => {
            instance::transfer_publish_conn(ctx, &req.params).map_err(ActionError::from)
        }
        action::INSTANCE_TRANSFER_RESTORE => instance::transfer_restore(ctx, &req.params),
        action::LOG_STREAMS_APPLY => {
            logs::streams_apply(ctx, &req.params).map_err(ActionError::from)
        }
        action::PROCESS_CREATE => processes::create_action(ctx, &req.params),
        action::PROCESS_UPDATE => processes::update_action(ctx, &req.params),
        action::PROCESS_START => processes::start_action(ctx, &req.params),
        action::PROCESS_STOP => processes::stop_action(ctx, &req.params),
        action::PROCESS_RESTART => processes::restart_action(ctx, &req.params),
        action::PROCESS_DESTROY => processes::destroy_action(ctx, &req.params),
        action::PROCESS_INSTALL_INSTANCE_DEFINITIONS => {
            processes::install_instance_definitions_action(ctx, &req.params)
        }
        action::SCHEDULE_CREATE => schedules::create_action(ctx, &req.params),
        action::SCHEDULE_ENABLE => schedules::enable_action(ctx, &req.params),
        action::SCHEDULE_DISABLE => schedules::disable_action(ctx, &req.params),
        action::SCHEDULE_RUN => schedules::run_action(ctx, &req.params),
        action::SCHEDULE_DESTROY => schedules::destroy_action(ctx, &req.params),
        action::SCHEDULE_INSTALL_INSTANCE_DEFINITIONS => {
            schedules::install_instance_definitions_action(ctx, &req.params)
        }
        action::CONN_SESSION_ISSUE => instance::session_issue(ctx, &req.params)
            .map_err(orbit_agent::conn_guest::host::action_error),
        action::CONN_SESSION_REVOKE => instance::session_revoke(ctx, &req.params)
            .map_err(orbit_agent::conn_guest::host::action_error),
        action::CONN_HOST_SESSION_ISSUE => orbit_agent::conn_guest::host::session_issue_action(
            &orbit_agent::conn_guest::host::LiveHost::default(),
            &req.params,
        )
        .map_err(orbit_agent::conn_guest::host::action_error),
        action::INSTANCE_CONNECTION_ENVIRONMENT => {
            instance::connection_environment(ctx, &req.params)
        }
        action::INSTANCE_SYNC_ENVIRONMENT => {
            instance::sync_environment(ctx, &req.params).map_err(ActionError::from)
        }
        action::FIREWALL_APPLY => firewall::apply(ctx, &req.params),
        action::FIREWALL_UFW_RETIRE => firewall::retire(ctx, &req.params),
        kind
        @ ("firewall.allow" | "firewall.deny" | "firewall.remove" | "firewall.cluster_lan") => {
            Err(firewall::retired(kind))
        }
        action::TOOL_INSTALL => tools::run(ctx, &req.params, orbit_agent_tools::install_action),
        action::TOOL_UPDATE => tools::run(ctx, &req.params, orbit_agent_tools::update_action),
        action::TOOL_REMOVE => tools::run(ctx, &req.params, orbit_agent_tools::remove_action),
        action::TOOL_CONVERGE => tools::run(ctx, &req.params, orbit_agent_tools::converge_action),
        action::TOOL_APT_REPOSITORY_ADD => tools::run(
            ctx,
            &req.params,
            orbit_agent_tools::apt_repository_add_action,
        ),
        action::TOOL_APT_REPOSITORY_REMOVE => tools::run(
            ctx,
            &req.params,
            orbit_agent_tools::apt_repository_remove_action,
        ),
        action::TOOL_MANAGER_LIST => {
            crate::observer::tool_manager_list(ctx, &req.params).map_err(ActionError::from)
        }
        action::VPN_CONVERGE => vpn::converge(ctx, &req.params),
        action::DNS_CONVERGE => roles::dns::converge(ctx, &req.params),
        action::NODE_WIREGUARD_CONVERGE => {
            vpn::node_converge(ctx, &req.params).map_err(ActionError::from)
        }
        action::HUB_SWITCH_PREPARE => hub_switch::prepare(ctx, &req.params),
        action::HUB_SWITCH_EXECUTE => hub_switch::execute(ctx, &req.params),
        action::HUB_SWITCH_CONFIRM => hub_switch::confirm(ctx, &req.params),
        action::HUB_SWITCH_ROLLBACK => hub_switch::rollback(ctx, &req.params),
        action::VPN_HUB_FENCE => hub_switch::fence(ctx, &req.params),
        action::VPN_HUB_RETIRE => hub_switch::retire(ctx, &req.params),
        action::VPN_HUB_HANDSHAKES => hub_switch::handshakes(ctx, &req.params),
        action::BROKER_PASSIVE_INSTALL => hub_switch::broker_passive_install(ctx, &req.params),
        action::BROKER_HANDOFF_STAGE => hub_switch::broker_handoff_stage(ctx, &req.params),
        action::BROKER_SOURCE_FENCE => hub_switch::broker_source_fence(ctx, &req.params),
        action::BROKER_EXPORT => hub_switch::broker_export(ctx, &req.params),
        action::BROKER_PULL_IMPORT => hub_switch::broker_pull_import(ctx, &req.params),
        action::BROKER_ACTIVATE => hub_switch::broker_activate(ctx, &req.params),
        action::BROKER_RETIRE => hub_switch::broker_retire(ctx, &req.params),
        action::NODE_POOL_EXPAND => storage::expand_pool(ctx, &req.params),
        action::INCUS_PEER_CLIENT_IDENTITY => instance::peer_client_identity(ctx, &req.params),
        action::INCUS_PEER_TRUST_ENSURE => instance::peer_trust_ensure(ctx, &req.params),
        action::MACOS_APP_SIGN => Err(ActionError::coded(
            orbit_proto::macos_signing::error_code::HOST_REFUSED,
            "macos.app_sign runs on macOS host mini only",
        )),
        action::MACOS_APP_INSTALL => Err(ActionError::coded(
            orbit_proto::macos_app_install::error_code::HOST_REFUSED,
            "macos.app_install runs on macOS nodes only",
        )),
        action::REMOTE_CONTROL_DROP_PEER => {
            orbit_agent::remote_control_terminal::linux::drop_peer(&ctx.terminal, &req.params)
        }
        action::REMOTE_CONTROL_TERMINAL_CONVERGE => terminal::converge(ctx, &req.params),
        action::DEVICES_CONVERGE => Err(ActionError::coded(
            "devices.host_refused",
            "devices.converge runs on macOS hosts only",
        )),
        action::MACOS_IOS_DELIVERY => Err(ActionError::coded(
            orbit_proto::ios_delivery::error_code::HOST_REFUSED,
            "macos.ios_delivery runs on physical macOS delivery hosts only",
        )),
        other => {
            Err(ActionError::from(format!("unknown action kind: {other}"))
                .with_code("action.unknown"))
        }
    };
    readmit(ctx, req, &result);
    match instance::owner_refresh(&ctx.roles, &req.kind, &req.params, result.is_ok()) {
        instance::OwnerRefresh::Skip => {}
        instance::OwnerRefresh::Instance { project, name } => phases.time("egress", || {
            roles::egress::owners::refresh_instance(&ctx.roles, &project, &name);
        }),
        instance::OwnerRefresh::Full => phases.time("egress", || {
            roles::egress::owners::refresh(&ctx.roles);
        }),
    }
    if create || req.kind == action::INSTANCE_DESTROY {
        add_order_phases(&mut result, req, &phases);
    }
    finalize(req.id, &req.kind, result)
}

/// A destroy here ends the Instance's model access ([`instance::destroy`]), also when it fails. Only an order that made
/// the Instance here again gives it back, such as the import of one that moved away before.
fn readmit(ctx: &Context, req: &ActionRequest, result: &Result<serde_json::Value, ActionError>) {
    if result.is_ok()
        && matches!(
            req.kind.as_str(),
            action::INSTANCE_CREATE | action::INSTANCE_TRANSFER_IMPORT
        )
        && let Some(id) = req.params["instance_id"].as_i64()
    {
        ctx.model_access.readmit(id);
    }
}

/// Adds the phases around an order's work, its wait for the Instance (`lock`) and the egress refresh after it, to the
/// phases it answers.
fn add_order_phases(result: &mut Result<Value, ActionError>, req: &ActionRequest, phases: &Phases) {
    match result {
        Ok(answer) => {
            phases.merge(&answer["phases"]);
            answer["phases"] = phases.to_value();
        }
        Err(error) => tracing::info!(
            order = %req.id,
            kind = req.kind,
            instance_id = req.params["instance_id"].as_u64(),
            code = error.code(),
            phases = %phases.to_value(),
            "instance order failed"
        ),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;
    use uuid::Uuid;

    /// The failed destroy left a container that the Hub still knows, so everything short of making the Instance here
    /// again keeps it out.
    #[test]
    fn only_a_successful_create_or_import_ends_a_local_eviction() {
        use orbit_ai_forwarder::{CredentialDecision, InstanceCredential, Upstream};
        let ctx = ctx();
        let key = InstanceCredential::new(format!("instance-7.{}", "A".repeat(43)));
        let evicted = || {
            ctx.model_access.upstream(&key, |_| false)
                == Upstream::Refused(CredentialDecision::Revoked)
        };
        // Refused before it removes anything, since this host has no container of the Instance.
        let _ = instance::destroy(&ctx, &json!({"instance_id": 7}));
        assert!(evicted());
        let settled = |kind: &str, result: Result<serde_json::Value, ActionError>| {
            ctx.model_access.evict(7);
            let req = ActionRequest {
                id: Uuid::nil(),
                kind: kind.into(),
                params: json!({"instance_id": 7}),
            };
            readmit(&ctx, &req, &result);
            !evicted()
        };
        for kind in [
            action::INSTANCE_DESTROY,
            action::INSTANCE_WAKE,
            action::INSTANCE_TRANSFER_RESTORE,
            action::NODE_CONVERGE,
        ] {
            assert!(!settled(kind, Ok(json!({}))), "{kind}");
        }
        for kind in [action::INSTANCE_CREATE, action::INSTANCE_TRANSFER_IMPORT] {
            assert!(!settled(kind, Err("no".into())), "{kind}");
            assert!(settled(kind, Ok(json!({}))), "{kind}");
        }
    }

    pub(crate) fn ctx() -> Context {
        let state = std::env::temp_dir()
            .join(format!("orbit-agent-test-{}", Uuid::new_v4()))
            .to_string_lossy()
            .into_owned();
        Context {
            started_at: Utc::now(),
            node: "test".into(),
            session_key: crate::observer::state::SessionKey::new().unwrap(),
            agent_unit: "next-agent.service".into(),
            nats_credentials: std::path::PathBuf::from(&state).join("nats.nkey"),
            broker: hub_switch::Broker::new("nats://127.0.0.1:4222"),
            journal_dir: std::path::PathBuf::from(&state).join("journal"),
            roles: roles::Settings {
                firewall_ports: None,
                agent_nats_port: std::num::NonZeroU16::new(4253).unwrap(),
                prefix: "orbit".into(),
                wireguard_interface: None,
                http_port: 80,
                https_port: 443,
                websocket_port: 8790,
                postgres_port: 5432,
                varnish_port: orbit_proto::role_settings::DEFAULT_VARNISH_PORT,
                varnish_admin_port: orbit_proto::role_settings::DEFAULT_VARNISH_ADMIN_PORT,
                varnish_origin_port: orbit_proto::role_settings::DEFAULT_VARNISH_ORIGIN_PORT,
                varnish_memory_mb: orbit_proto::role_settings::DEFAULT_VARNISH_MEMORY_MB,
                varnish_ignore_cookies: orbit_proto::role_settings::default_varnish_ignore_cookies(
                ),
                state: state.clone(),
                instance_proxy: None,
                instance_project: None,
                instance_pool: None,
                zfs_parent_dataset: None,
                zfs_arc_max: None,
                release_pool_size: None,
                role_settings: None,
                runtimes: None,
                conn_server: None,
                conn_server_url: roles::EphemeralUrl::none(),
                provider_clis: None,
                broker: None,
                pki: None,
                agent: roles::AgentBinary {
                    path: "/opt/orbit-agent/0123456789ab/bin/orbit-agent".into(),
                },
            },
            link: None,
            model_forwarding: tokio::sync::watch::Sender::new(false),
            model_access: std::sync::Arc::default(),
            websocket_enabled: tokio::sync::watch::Sender::new(false),
            websocket_ready: tokio::sync::watch::channel(false).1,
            subject_prefix: "orbit".into(),
            schedule_runs_queued: Default::default(),
            logs: logs::Hub::detached(),
            running: bus::Running::default(),
            hibernation: crate::wake::idle::Settings::default(),
            recent_use: std::sync::Arc::new(crate::wake::idle::RecentUse::default()),
            route_requests: std::sync::Arc::default(),
            deferred_conn_servers: std::sync::Arc::new(
                orbit_agent::conn_guest::DeferredConnServerSet::default(),
            ),
            lan_peers_trigger: std::sync::Arc::new(tokio::sync::Notify::new()),
            hub_key: Default::default(),
            hub_origin: Default::default(),
            lane: None,
            terminal: terminal::tests::Machine::new().terminal(),
            task_insights: task_insights(&state),
            advisories: advisories(&state),
        }
    }

    fn req(kind: &str) -> ActionRequest {
        ActionRequest {
            id: Uuid::new_v4(),
            kind: kind.into(),
            params: json!({}),
        }
    }

    #[test]
    fn ping_succeeds() {
        let ctx = ctx();
        let r = req("ping");
        let res = dispatch(&ctx, &r);
        assert!(res.ok, "{res:?}");
        assert_eq!(res.id, r.id);
        assert!(
            res.output["hostname"]
                .as_str()
                .is_some_and(|h| !h.is_empty())
        );
        assert!(res.output["agent_uptime_secs"].is_number());
        assert!(res.error.is_none());
    }

    #[test]
    fn an_orders_lock_and_egress_join_the_phases_it_answers() {
        let phases = Phases::default();
        phases.time("lock", || ());
        phases.time("egress", || ());
        let container = json!({"state": "done", "seconds": 1.0, "ms": 1000});
        let answer = json!({"removed": true, "phases": {"container": container}});
        let mut result = Ok(answer);
        add_order_phases(&mut result, &req(action::INSTANCE_DESTROY), &phases);
        let answer = result.unwrap();
        assert_eq!(answer["removed"], true);
        assert_eq!(answer["phases"]["container"], container);
        for phase in ["lock", "egress"] {
            assert!(answer["phases"][phase]["ms"].is_u64(), "{phase}");
        }
        let mut failed = Err(ActionError::coded("instance.nested_detach_unsafe", "no"));
        add_order_phases(&mut failed, &req(action::INSTANCE_DESTROY), &phases);
        assert_eq!(failed.unwrap_err().code(), "instance.nested_detach_unsafe");
    }

    fn req_with(kind: &str, params: serde_json::Value) -> ActionRequest {
        ActionRequest {
            id: Uuid::new_v4(),
            kind: kind.into(),
            params,
        }
    }

    #[test]
    fn role_add_and_remove_record_the_role() {
        // The Hub role installs nothing, so this runs no host steps.
        let ctx = ctx();
        let res = dispatch(&ctx, &req_with("role.add", json!({"role": "hub"})));
        assert!(res.ok, "{res:?}");
        assert_eq!(res.output["role"], "hub");
        assert_eq!(res.output["installed"], true);
        assert_eq!(res.output["steps"], json!([]));
        let mark = format!("{}/hub", ctx.roles.role_marks());
        assert!(std::path::Path::new(&mark).exists());

        let res = dispatch(&ctx, &req_with("role.remove", json!({"role": "hub"})));
        assert!(res.ok, "{res:?}");
        assert_eq!(res.output["removed"], true);
        assert_eq!(res.output["purged"], false);
        assert!(!std::path::Path::new(&mark).exists());
        let _ = std::fs::remove_dir_all(&ctx.roles.state);
    }

    #[test]
    fn role_remove_rejects_a_bad_purge() {
        let ctx = ctx();
        let res = dispatch(
            &ctx,
            &req_with("role.remove", json!({"role": "hub", "purge": "yes"})),
        );
        assert_eq!(res.error.as_deref(), Some("params.purge must be a boolean"));
    }

    #[test]
    fn role_add_rejects_unknown_or_missing_role() {
        let ctx = ctx();
        let res = dispatch(&ctx, &req_with("role.add", json!({"role": "relay"})));
        assert_eq!(res.error.as_deref(), Some("unknown role: relay"));
        let res = dispatch(&ctx, &req_with("role.remove", json!({})));
        assert_eq!(res.error.as_deref(), Some("params.role is required"));
    }

    #[test]
    fn node_remove_answers_with_systemd_state() {
        let ctx = ctx();
        let res = dispatch(&ctx, &req("node.remove"));
        assert!(res.ok, "{res:?}");
        assert_eq!(res.output["unit"], "next-agent.service");
        assert_eq!(
            res.output["systemd"],
            orbit_agent_tools::agent_install::under_systemd()
        );
    }

    #[test]
    fn firewall_apply_checks_its_input_before_the_kernel() {
        let ctx = ctx();
        let params = json!({"snapshot": {
            "revision": 1, "rules": [], "cluster_lan": [],
            "transport_ports": {"nats": 4252, "agent_nats": 4253, "wireguard": 51821},
            "added_later": true,
        }});
        let res = dispatch(&ctx, &req_with("firewall.apply", params));
        assert_eq!(res.error_code.as_deref(), Some("firewall.input_invalid"));
    }

    /// Queued before the agent updated, from a Hub that changed one part of the firewall at a time.
    #[test]
    fn an_order_for_one_part_of_the_firewall_ends_with_a_code() {
        let ctx = ctx();
        for kind in [
            "firewall.allow",
            "firewall.deny",
            "firewall.remove",
            "firewall.cluster_lan",
        ] {
            let res = dispatch(&ctx, &req(kind));
            assert_eq!(
                res.error_code.as_deref(),
                Some("firewall.order_retired"),
                "{kind}"
            );
        }
    }

    #[test]
    fn slice_five_kinds_reach_their_actions() {
        // Each kind answers its own input check, never "unknown action kind".
        let ctx = ctx();
        for (kind, error) in [
            (
                "database_server.destroy",
                "params.driver must be pgsql, mysql or redis",
            ),
            (
                "database.import",
                "params must hold import, address, database, username, password and dump",
            ),
            (
                "database.write",
                "params must hold driver, address, port, database, username, password and sql",
            ),
        ] {
            let res = dispatch(&ctx, &req(kind));
            assert_eq!(res.error.as_deref(), Some(error), "{kind}");
        }
        let listener = dispatch(&ctx, &req(action::WEBSOCKET_LISTENER));
        assert!(
            listener
                .error
                .as_deref()
                .is_some_and(|err| err.starts_with("params.listener:"))
        );
    }

    #[test]
    fn vpn_kinds_reach_their_actions() {
        let ctx = ctx();
        let res = dispatch(&ctx, &req("vpn.converge"));
        assert!(
            res.error
                .as_deref()
                .unwrap()
                .starts_with("vpn.input_invalid: "),
            "{res:?}"
        );
        let hub = json!({
            "address": "10.6.0.1/24", "listen_port": 51820, "peers": [], "dns": {},
            "transport_ports": {"nats": 4222, "agent_nats": 4223, "wireguard": 51820},
        });
        let res = dispatch(&ctx, &req_with("vpn.converge", hub));
        assert_eq!(
            res.error.as_deref(),
            Some("vpn.role_missing: add the vpn role first"),
            "a node without the vpn role never becomes a hub"
        );
        let res = dispatch(&ctx, &req("node.wireguard_converge"));
        assert!(
            res.error
                .as_deref()
                .unwrap()
                .starts_with("wireguard.input_invalid: "),
            "{res:?}"
        );

        let marks = ctx.roles.role_marks();
        std::fs::create_dir_all(&marks).unwrap();
        std::fs::write(format!("{marks}/vpn"), b"").unwrap();
        let node = json!({
            "address": "10.6.0.5/24",
            "hub": {"public_key": "HHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHA=", "endpoint": "vpn.example:51820", "allowed_ips": "10.6.0.0/24"},
            "dns": null
        });
        let res = dispatch(&ctx, &req_with("node.wireguard_converge", node));
        assert!(
            res.error
                .as_deref()
                .unwrap()
                .starts_with("wireguard.node_is_hub"),
            "{res:?}"
        );
        let _ = std::fs::remove_dir_all(&ctx.roles.state);
    }

    #[test]
    fn dns_converge_needs_the_dns_role_and_never_the_vpn_role() {
        let ctx = ctx();
        let res = dispatch(&ctx, &req(action::DNS_CONVERGE));
        assert!(
            res.error
                .as_deref()
                .unwrap()
                .starts_with("dns.input_invalid: "),
            "{res:?}"
        );
        let zone = json!({
            "listen": "10.6.0.9", "lan": "192.168.6.10",
            "zone": {"records": {"hub.orbit": "10.6.0.2"}},
        });
        let res = dispatch(&ctx, &req_with(action::DNS_CONVERGE, zone.clone()));
        assert_eq!(
            res.error.as_deref(),
            Some("dns.role_missing: add the dns role first")
        );
        let invalid = json!({"listen": "10.6.0.9", "zone": {"records": {"Bad Name": "10.6.0.2"}}});
        let res = dispatch(&ctx, &req_with(action::DNS_CONVERGE, invalid));
        assert!(
            res.error
                .as_deref()
                .unwrap()
                .starts_with("vpn.dns_zone_invalid"),
            "{res:?}"
        );

        // A DNS-only node: the dns role, no vpn role.
        let marks = ctx.roles.role_marks();
        std::fs::create_dir_all(&marks).unwrap();
        std::fs::write(format!("{marks}/dns"), b"").unwrap();
        // No orbit-dns build is staged: the zone is saved for the service, and the Orbit Agent never serves it.
        let res = dispatch(&ctx, &req_with(action::DNS_CONVERGE, zone.clone()));
        assert!(
            res.error
                .as_deref()
                .unwrap()
                .starts_with("dns.service_missing: "),
            "{res:?}"
        );
        let expected: orbit_vpn_zone::Published = serde_json::from_value(zone).unwrap();
        assert_eq!(
            orbit_agent_vpn::dns::ZoneFile::new(&ctx.roles.state)
                .saved()
                .unwrap(),
            Some(expected)
        );
        assert!(!std::path::Path::new(&format!("{marks}/vpn")).exists());
        let _ = std::fs::remove_dir_all(&ctx.roles.state);
    }

    #[test]
    fn node_setup_refuses_bad_params() {
        let ctx = ctx();
        let key = "ssh-ed25519 AAAA";
        for (params, error) in [
            (
                json!({"public_key": key, "harden_ssh": true}),
                "params.login_user is required",
            ),
            (
                json!({"login_user": "orbit", "public_key": key}),
                "params.harden_ssh must be a boolean",
            ),
            (
                json!({"login_user": "root", "public_key": key, "harden_ssh": true}),
                "params.login_user must be a user name other than root",
            ),
            (
                json!({"login_user": "orbit", "public_key": "x", "harden_ssh": true}),
                "params.public_key must be one SSH public key",
            ),
        ] {
            let res = dispatch(&ctx, &req_with("node.setup", params));
            assert_eq!(res.error.as_deref(), Some(error));
        }
    }

    /// `instance.sleep_frozen` is its own kind: this agent runs it, and an agent without it (any agent before this
    /// kind, such as one at `b978f3d5`) answers the `action.unknown` refusal below and touches no container, so a
    /// lagging node refuses a freeze-only sleep instead of running the ordinary sleep that can stop it.
    #[test]
    fn freeze_only_sleep_reaches_its_action() {
        let ctx = ctx();
        let res = dispatch(
            &ctx,
            &req_with(
                action::INSTANCE_SLEEP_FROZEN,
                json!({"instance_id": 7, "production": true}),
            ),
        );
        assert!(!res.ok);
        assert_eq!(
            res.error_code.as_deref(),
            Some("instance.sleep_unsupported")
        );
    }

    /// The Hub branches on the code: it defers or reports an asleep Instance, and fails every other revocation.
    #[test]
    fn a_session_order_for_a_container_that_does_not_run_answers_its_code() {
        let ctx = ctx();
        let issue = json!({
            "instance_id": 7,
            "subject": "orbit-held-synthetic",
            "label": "phone via Orbit",
            "seal_to": orbit_proto::seal::SealKey::generate().public(),
        });
        let revoke = json!({"instance_id": 7, "subjects": ["orbit-held-synthetic"]});
        let run = |kind, params: &serde_json::Value, status| {
            instance::test_container_status(status);
            dispatch(&ctx, &req_with(kind, params.clone()))
        };
        for (kind, params) in [
            (action::CONN_SESSION_ISSUE, &issue),
            (action::CONN_SESSION_REVOKE, &revoke),
        ] {
            for (status, state) in [("Frozen", "frozen"), ("Stopped", "stopped")] {
                let res = run(kind, params, Some(status));
                assert_eq!(
                    res.error_code.as_deref(),
                    Some("conn.environment_asleep"),
                    "{kind}"
                );
                assert_eq!(
                    res.error.unwrap(),
                    format!("conn.environment_asleep: instance 7 is {state}; wake it first")
                );
            }
        }
        let missing = run(action::CONN_SESSION_ISSUE, &issue, None);
        assert_eq!(
            missing.error_code.as_deref(),
            Some("conn.environment_missing")
        );
        // A container that is gone holds no session, so its revoke is done.
        assert!(run(action::CONN_SESSION_REVOKE, &revoke, None).ok);
        // An error without a code keeps the general one.
        let invalid = run(action::CONN_SESSION_REVOKE, &json!({}), None);
        assert_eq!(invalid.error_code.as_deref(), Some("operation.failed"));
    }

    #[test]
    fn unknown_kind_fails() {
        let ctx = ctx();
        let r = req("nope");
        let res = dispatch(&ctx, &r);
        assert!(!res.ok);
        assert_eq!(res.id, r.id);
        assert_eq!(res.error.as_deref(), Some("unknown action kind: nope"));
        assert_eq!(res.error_code.as_deref(), Some("action.unknown"));
    }

    /// Each secret shape a failed step's stderr can carry, with the secret it holds.
    pub(crate) const SECRET_SHAPES: [(&str, &str); 6] = [
        ("+ TOKEN=s3cr3t-step-value", "s3cr3t-step-value"),
        (
            "> Authorization: token s3cr3t-header-value",
            "s3cr3t-header-value",
        ),
        ("curl: Bearer s3cr3tbearervalue01", "s3cr3tbearervalue01"),
        (
            "remote: ghp_0123456789abcdefghijABCDEFGHIJ",
            "ghp_0123456789abcdefghijABCDEFGHIJ",
        ),
        (
            "remote: ghs_0123456789abcdefghijABCDEFGHIJ",
            "ghs_0123456789abcdefghijABCDEFGHIJ",
        ),
        (
            "fatal: unable to access 'https://x-access-token:s3cr3t-url-value@github.com/o/r.git/'",
            "s3cr3t-url-value",
        ),
    ];

    #[test]
    fn a_failed_actions_error_is_redacted() {
        let ctx = ctx();
        for (stderr, secret) in SECRET_SHAPES {
            // The kind comes back in the error, as a step's stderr does.
            let res = dispatch(&ctx, &req(stderr));
            let error = res.error.unwrap();
            assert!(!res.ok);
            assert!(!error.contains(secret), "{error}");
            assert!(error.contains(orbit_redact::REDACTED), "{error}");
        }
    }

    #[test]
    fn colored_tokens_and_pem_tails_without_begin_are_redacted_in_dispatch() {
        let ctx = ctx();
        let token = "ghp_0123456789abcdefghijABCDEFGHIJ";
        let colored = format!("remote: \x1b[31m{token}\x1b[0m denied");
        let res = dispatch(&ctx, &req(&colored));
        let error = res.error.unwrap();
        assert!(!error.contains(token), "{error}");
        assert!(!error.contains('\x1b'), "{error}");
        assert!(error.contains(orbit_redact::REDACTED), "{error}");

        let pem_body = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASC";
        let pem_tail = format!("{pem_body}\n-----END PRIVATE KEY-----\nafter");
        let res = dispatch(&ctx, &req(&pem_tail));
        let error = res.error.unwrap();
        assert!(!error.contains(pem_body), "{error}");
        assert!(!error.contains("-----END PRIVATE KEY-----"), "{error}");
        assert!(error.contains("after"), "{error}");
    }

    #[test]
    fn converge_ok_result_with_step_error_is_redacted_in_journal_and_receipt() {
        let ctx = ctx();
        let secret = "s3cr3t-converge-url";
        let colored_token = "ghp_0123456789abcdefghijABCDEFGHIJ";
        let pem_body = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASC";
        let step_error = format!(
            "fatal: unable to access 'https://x-access-token:{secret}@github.com/o/r.git/'\n\
             \x1b[31m{colored_token}\x1b[0m\n\
             {pem_body}\n-----END PRIVATE KEY-----\nstep failed"
        );

        let journal = journal::Journal::open(&ctx.journal_dir).unwrap();

        // 1. tool.converge Ok output carrying per-repository and per-tool step errors.
        let tool_res = finalize(
            Uuid::new_v4(),
            action::TOOL_CONVERGE,
            Ok(json!({
                "repositories": [{
                    "name": "private-repo",
                    "status": "failed",
                    "error_code": "tool.repository_failed",
                    "error": step_error
                }],
                "tools": [{
                    "id": 1,
                    "package": "foo",
                    "manager": "apt",
                    "status": "failed",
                    "error_code": "tool.manager_failed",
                    "error": step_error
                }],
                "changed": 0
            })),
        );
        assert!(tool_res.ok);
        let order_id = "op-redact.tool.converge.0";
        journal
            .put(order_id, action::TOOL_CONVERGE, &tool_res)
            .unwrap();
        let raw_journal =
            std::fs::read_to_string(ctx.journal_dir.join(format!("{order_id}.json"))).unwrap();
        let raw_receipt = serde_json::to_string(&orbit_proto::Receipt {
            order: order_id.into(),
            result: tool_res,
        })
        .unwrap();
        for (label, text) in [("journal", &raw_journal), ("receipt", &raw_receipt)] {
            assert!(!text.contains(secret), "{label} leaked URL secret: {text}");
            assert!(
                !text.contains(colored_token),
                "{label} leaked colored token: {text}"
            );
            assert!(!text.contains(pem_body), "{label} leaked PEM body: {text}");
            assert!(text.contains("step failed"), "{label} dropped tail: {text}");
        }

        // 2. node.converge Ok output carrying a credentialed URL, colored token, and PEM tail.
        let node_res = finalize(
            Uuid::new_v4(),
            action::NODE_CONVERGE,
            Ok(json!({
                "roles": {
                    "app-dev": {
                        "status": "failed",
                        "error": step_error,
                        "duration_ms": 12
                    }
                },
                "state": {}
            })),
        );
        assert!(node_res.ok);
        let node_order = "op-redact.node.converge.0";
        journal
            .put(node_order, action::NODE_CONVERGE, &node_res)
            .unwrap();
        let raw_node_journal =
            std::fs::read_to_string(ctx.journal_dir.join(format!("{node_order}.json"))).unwrap();
        let node_receipt = serde_json::to_string(&orbit_proto::Receipt {
            order: node_order.into(),
            result: node_res,
        })
        .unwrap();
        for (label, text) in [("journal", &raw_node_journal), ("receipt", &node_receipt)] {
            assert!(!text.contains(secret), "{label} leaked URL secret: {text}");
            assert!(
                !text.contains(colored_token),
                "{label} leaked colored token: {text}"
            );
            assert!(!text.contains(pem_body), "{label} leaked PEM body: {text}");
            assert!(text.contains("step failed"), "{label} dropped tail: {text}");
        }
        let _ = std::fs::remove_dir_all(&ctx.roles.state);
    }

    #[test]
    fn ok_data_results_stay_intact_through_finalize() {
        let digest = "a".repeat(64);
        let cert = "-----BEGIN CERTIFICATE-----\nMIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8A\n-----END CERTIFICATE-----\n";

        let ws = finalize(
            Uuid::new_v4(),
            action::WEBSOCKET_LISTENER,
            Ok(json!({"listener": {"certificate": cert}})),
        );
        assert_eq!(ws.output["listener"]["certificate"], cert);

        let export = finalize(
            Uuid::new_v4(),
            action::INSTANCE_TRANSFER_EXPORT,
            Ok(json!({"transfer": "op-1", "sha256": digest, "bytes": 10})),
        );
        assert_eq!(export.output["sha256"], digest);
    }

    #[test]
    fn linux_executor_refuses_macos_app_sign_with_host_refused() {
        let ctx = ctx();
        let r = req(action::MACOS_APP_SIGN);
        let res = dispatch(&ctx, &r);
        assert!(!res.ok);
        assert_eq!(
            res.error_code.as_deref(),
            Some(orbit_proto::macos_signing::error_code::HOST_REFUSED)
        );
    }

    #[test]
    fn linux_executor_refuses_macos_app_install_with_host_refused() {
        let ctx = ctx();
        let r = req(action::MACOS_APP_INSTALL);
        let res = dispatch(&ctx, &r);
        assert!(!res.ok);
        assert_eq!(
            res.error_code.as_deref(),
            Some(orbit_proto::macos_app_install::error_code::HOST_REFUSED)
        );
    }

    #[test]
    fn linux_executor_refuses_macos_ios_delivery_with_host_refused() {
        let ctx = ctx();
        let r = req(action::MACOS_IOS_DELIVERY);
        let res = dispatch(&ctx, &r);
        assert!(!res.ok);
        assert_eq!(
            res.error_code.as_deref(),
            Some(orbit_proto::ios_delivery::error_code::HOST_REFUSED)
        );
    }
}
