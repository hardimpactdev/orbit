//! Carries out actions the Gateway sends over `<prefix>.agent.<node>.action`.
//!
//! To add an action: write one `fn(&Context, &Value) -> Result<Value, String>` in an
//! action module and add one arm to `dispatch`.

mod database;
pub mod firewall;
mod instance;
pub mod logs;
mod node_remove;
mod ping;
mod process;
pub mod processes;
mod role;
pub mod roles;
mod route;
pub mod schedules;
pub mod tools;
mod websocket;

use chrono::{DateTime, Utc};
use futures::StreamExt;
use orbit_proto::{ActionRequest, ActionResult, action};
use uuid::Uuid;

pub(crate) use websocket::group_id;

/// The agent's NATS connection and the runtime it runs on, for actions that read JetStream (a database import's
/// dump) from their blocking thread.
#[derive(Clone)]
pub struct Nats {
    pub client: async_nats::Client,
    pub runtime: tokio::runtime::Handle,
}

/// What an action may need to know about the agent.
pub struct Context {
    pub started_at: DateTime<Utc>,
    /// The systemd unit the agent runs as (`ORBIT_AGENT_UNIT`).
    pub agent_unit: String,
    /// Names, ports and folders the role steps use.
    pub roles: roles::Settings,
    pub nats: Option<Nats>,
    /// The NATS subject prefix (`ORBIT_SUBJECT_PREFIX`), which also names the transfer bucket.
    pub subject_prefix: String,
    /// The node's live log streams.
    pub logs: logs::Hub,
}

/// Runs one action by its kind.
pub fn dispatch(ctx: &Context, req: &ActionRequest) -> ActionResult {
    let result = match req.kind.as_str() {
        action::PING => ping::ping(ctx, &req.params),
        action::ROLE_ADD => role::add(ctx, &req.params),
        action::ROLE_REMOVE => role::remove(ctx, &req.params),
        action::NODE_REMOVE => node_remove::node_remove(ctx, &req.params),
        action::ROUTE_CADDY_CONVERGE => route::converge(ctx, &req.params),
        action::DATABASE_SERVER_CREATE => database::server_create(ctx, &req.params),
        action::DATABASE_CREATE => database::create(ctx, &req.params),
        action::DATABASE_DESTROY => database::destroy(ctx, &req.params),
        action::DATABASE_USER_CREATE => database::user_create(ctx, &req.params),
        action::DATABASE_SERVER_DESTROY => database::server_destroy(ctx, &req.params),
        action::DATABASE_IMPORT => database::import::start(ctx, &req.params),
        action::DATABASE_IMPORT_READ => database::import::read(ctx, &req.params),
        action::DATABASE_READ => database::read::read(ctx, &req.params),
        action::DATABASE_WRITE => database::read::write(ctx, &req.params),
        action::WEBSOCKET_REGISTRY_APPLY => websocket::registry_apply(ctx, &req.params),
        action::WEBSOCKET_APP_ROTATE => websocket::app_rotate(ctx, &req.params),
        action::WEBSOCKET_RUNTIME_READ => websocket::runtime_read(ctx, &req.params),
        action::INSTANCE_CREATE => instance::create(ctx, &req.params),
        action::INSTANCE_RUN_STEPS => instance::run_steps(ctx, &req.params),
        action::INSTANCE_START => instance::start(ctx, &req.params),
        action::INSTANCE_SEED => instance::seed(ctx, &req.params),
        action::INSTANCE_DESTROY => instance::destroy(ctx, &req.params),
        action::INSTANCE_SLEEP => instance::sleep(ctx, &req.params),
        action::INSTANCE_WAKE => instance::wake(ctx, &req.params),
        action::INSTANCE_ACTIVITY => instance::activity(ctx, &req.params),
        action::INSTANCE_LOGS => logs::instance_logs(ctx, &req.params),
        action::INSTANCE_TRANSFER_EXPORT => instance::transfer_export(ctx, &req.params),
        action::INSTANCE_TRANSFER_IMPORT => instance::transfer_import(ctx, &req.params),
        action::INSTANCE_TRANSFER_RESTORE => instance::transfer_restore(ctx, &req.params),
        action::LOG_STREAMS_APPLY => logs::streams_apply(ctx, &req.params),
        action::PROCESS_CREATE => processes::create_action(ctx, &req.params),
        action::PROCESS_START => processes::start_action(ctx, &req.params),
        action::PROCESS_STOP => processes::stop_action(ctx, &req.params),
        action::PROCESS_RESTART => processes::restart_action(ctx, &req.params),
        action::PROCESS_DESTROY => processes::destroy_action(ctx, &req.params),
        action::PROCESS_LOGS => processes::logs_action(ctx, &req.params),
        action::SCHEDULE_CREATE => schedules::create_action(ctx, &req.params),
        action::SCHEDULE_ENABLE => schedules::enable_action(ctx, &req.params),
        action::SCHEDULE_DISABLE => schedules::disable_action(ctx, &req.params),
        action::SCHEDULE_RUN => schedules::run_action(ctx, &req.params),
        action::SCHEDULE_DESTROY => schedules::destroy_action(ctx, &req.params),
        action::SCHEDULE_LOGS => schedules::logs_action(ctx, &req.params),
        action::SCHEDULE_INSTALL_INSTANCE_DEFINITIONS => {
            schedules::install_instance_definitions_action(ctx, &req.params)
        }
        action::INSTANCE_CONNECTION_ENVIRONMENT => {
            instance::connection_environment(ctx, &req.params)
        }
        action::FIREWALL_ALLOW => firewall::allow(ctx, &req.params),
        action::FIREWALL_DENY => firewall::deny(ctx, &req.params),
        action::FIREWALL_REMOVE => firewall::remove(ctx, &req.params),
        action::FIREWALL_LIST => firewall::list(ctx, &req.params),
        action::TOOL_INSTALL => tools::install_action(ctx, &req.params),
        action::TOOL_UPDATE => tools::update_action(ctx, &req.params),
        action::TOOL_REMOVE => tools::remove_action(ctx, &req.params),
        action::TOOL_CONVERGE => tools::converge_action(ctx, &req.params),
        action::TOOL_APT_REPOSITORY_ADD => tools::apt_repository_add_action(ctx, &req.params),
        action::TOOL_APT_REPOSITORY_REMOVE => tools::apt_repository_remove_action(ctx, &req.params),
        action::TOOL_SCAN => crate::observer::tool_scan(ctx, &req.params),
        action::TOOL_MANAGER_LIST => crate::observer::tool_manager_list(ctx, &req.params),
        other => Err(format!("unknown action kind: {other}")),
    };
    match result {
        Ok(output) => ActionResult::success(req.id, output),
        Err(error) => ActionResult::failure(req.id, error),
    }
}

/// Answers action requests on `subject` until the subscription ends.
pub async fn run(client: async_nats::Client, subject: String, ctx: Context) -> anyhow::Result<()> {
    let ctx = std::sync::Arc::new(ctx);
    let mut sub = client.subscribe(subject).await?;
    while let Some(msg) = sub.next().await {
        let Some(reply) = msg.reply.clone() else {
            tracing::warn!("action request without reply subject, ignored");
            continue;
        };
        let client = client.clone();
        let ctx = ctx.clone();
        tokio::spawn(async move {
            let mut kind = String::new();
            let result = match serde_json::from_slice::<ActionRequest>(&msg.payload) {
                Ok(req) => {
                    tracing::info!(id = %req.id, kind = %req.kind, "action");
                    kind = req.kind.clone();
                    // Actions may block (commands, files); keep them off the async workers.
                    let ctx = ctx.clone();
                    tokio::task::spawn_blocking(move || dispatch(&ctx, &req))
                        .await
                        .unwrap_or_else(|err| {
                            ActionResult::failure(Uuid::nil(), format!("action panicked: {err}"))
                        })
                }
                Err(err) => {
                    ActionResult::failure(Uuid::nil(), format!("invalid action request: {err}"))
                }
            };
            match serde_json::to_vec(&result) {
                Ok(body) => {
                    if let Err(err) = client.publish(reply, body.into()).await {
                        tracing::warn!(%err, "action reply failed");
                    }
                }
                Err(err) => tracing::warn!(%err, "action reply encode failed"),
            }
            // Work that must happen after the Gateway has the answer.
            if kind == action::NODE_REMOVE && result.ok {
                let _ = client.flush().await;
                let _ = tokio::task::spawn_blocking(move || node_remove::stop_self(&ctx)).await;
            }
        });
    }
    anyhow::bail!("action subscription ended")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    pub(crate) fn ctx() -> Context {
        Context {
            started_at: Utc::now(),
            agent_unit: "next-agent.service".into(),
            roles: roles::Settings {
                prefix: "orbit".into(),
                http_port: 80,
                https_port: 443,
                websocket_port: 8790,
                postgres_port: 5432,
                state: std::env::temp_dir()
                    .join(format!("orbit-agent-test-{}", Uuid::new_v4()))
                    .to_string_lossy()
                    .into_owned(),
                instance_proxy: None,
                agent: roles::AgentBinary {
                    path: "/opt/orbit-runtime/0123456789ab/bin/orbit-agent".into(),
                    digest: "0123456789ab".into(),
                },
            },
            nats: None,
            subject_prefix: "orbit".into(),
            logs: logs::Hub::detached(),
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

    fn req_with(kind: &str, params: serde_json::Value) -> ActionRequest {
        ActionRequest {
            id: Uuid::new_v4(),
            kind: kind.into(),
            params,
        }
    }

    #[test]
    fn role_add_and_remove_record_the_role() {
        // The gateway role installs nothing, so this runs no host steps.
        let ctx = ctx();
        let res = dispatch(&ctx, &req_with("role.add", json!({"role": "gateway"})));
        assert!(res.ok, "{res:?}");
        assert_eq!(res.output["role"], "gateway");
        assert_eq!(res.output["installed"], true);
        assert_eq!(res.output["steps"], json!([]));
        let mark = format!("{}/gateway", ctx.roles.role_marks());
        assert!(std::path::Path::new(&mark).exists());

        let res = dispatch(&ctx, &req_with("role.remove", json!({"role": "gateway"})));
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
            &req_with("role.remove", json!({"role": "gateway", "purge": "yes"})),
        );
        assert_eq!(res.error.as_deref(), Some("params.purge must be a boolean"));
    }

    #[test]
    fn role_add_rejects_unknown_or_missing_role() {
        let ctx = ctx();
        let res = dispatch(&ctx, &req_with("role.add", json!({"role": "vpn"})));
        assert_eq!(res.error.as_deref(), Some("unknown role: vpn"));
        let res = dispatch(&ctx, &req_with("role.remove", json!({})));
        assert_eq!(res.error.as_deref(), Some("params.role is required"));
    }

    #[test]
    fn node_remove_answers_with_systemd_state() {
        let ctx = ctx();
        let res = dispatch(&ctx, &req("node.remove"));
        assert!(res.ok, "{res:?}");
        assert_eq!(res.output["unit"], "next-agent.service");
        assert_eq!(res.output["systemd"], node_remove::under_systemd());
    }

    #[test]
    fn firewall_actions_check_their_input_before_the_kernel() {
        let ctx = ctx();
        let rule = json!({"id": 1, "port": "25", "protocol": "tcp", "source": "any"});
        for (kind, key, value, code) in [
            (
                "firewall.allow",
                "port",
                json!("smtp"),
                "firewall.port_invalid",
            ),
            (
                "firewall.deny",
                "source",
                json!("10.0.0.1/8"),
                "firewall.source_invalid",
            ),
            (
                "firewall.deny",
                "protocol",
                json!("icmp"),
                "firewall.protocol_invalid",
            ),
            ("firewall.allow", "id", json!(0), "firewall.input_invalid"),
        ] {
            let mut params = rule.clone();
            params[key] = value;
            let res = dispatch(&ctx, &req_with(kind, params));
            assert_eq!(res.error.as_deref(), Some(code), "{kind} {key}");
        }
        let res = dispatch(&ctx, &req_with("firewall.remove", rule));
        assert_eq!(
            res.error.as_deref(),
            Some("firewall.input_invalid"),
            "remove takes no id"
        );
    }

    #[test]
    fn slice_five_kinds_reach_their_actions() {
        // Each kind answers its own input check, never "unknown action kind".
        let ctx = ctx();
        for (kind, error) in [
            ("database_server.destroy", "params.driver must be pgsql"),
            (
                "database.import",
                "params must hold import, database, username, password and dump",
            ),
            (
                "database.import_read",
                "params must hold only the import key",
            ),
            ("database.read", "params.database is required"),
            ("database.write", "params.database is required"),
            ("websocket.app_rotate", "params.check.app_id is required"),
        ] {
            let res = dispatch(&ctx, &req(kind));
            assert_eq!(res.error.as_deref(), Some(error), "{kind}");
        }
        assert!(dispatch(&ctx, &req("websocket.runtime_read")).ok);
    }

    #[test]
    fn unknown_kind_fails() {
        let ctx = ctx();
        let r = req("nope");
        let res = dispatch(&ctx, &r);
        assert!(!res.ok);
        assert_eq!(res.id, r.id);
        assert_eq!(res.error.as_deref(), Some("unknown action kind: nope"));
    }
}
