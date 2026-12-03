//! Worker-side admission for `metrics.exporter_enable` and `metrics.exporter_disable`.
use std::{collections::BTreeMap, net::Ipv4Addr};

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    render::{self, Target},
    role_input::{
        self, MetricsAssignment, NodeRow, RoleRow, caddy_publication_for_node, catalog_config,
        connection_for_node, exporter_selected, gateway_paths, load_node, node_expects_caddy,
        reject, service_metrics_node,
    },
};
use crate::{
    activity_http::{Answer, error, gateway_db},
    credential_admission::Replay,
    engine,
    families::core_ops::metrics_exporter,
    firewall_swamp,
    public_http::{self, operation_replay_receipt},
    route_publication::{certificates::RoleCertificatePlan, contributions::Contributions},
};

pub(crate) const ENABLE_KIND: &str = "metrics.exporter_enable";
pub(crate) const DISABLE_KIND: &str = "metrics.exporter_disable";
const PREFERENCE_KEY: &str = "metrics.exporter.preference";
const ADMISSION_BUDGET_SECONDS: i64 = 600;

#[derive(Deserialize, Serialize)]
pub(crate) struct Request {
    pub(crate) node_id: i64,
    pub(crate) caddy: Vec<(i64, Contributions)>,
}

fn rust_exporter_preference_enabled() -> bool {
    std::env::var("ORBIT_RUST_METRICS_EXPORTER_PREFERENCE")
        .ok()
        .is_some_and(|raw| {
            matches!(
                raw.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
}

fn missing_node() -> Answer {
    error(
        StatusCode::NOT_FOUND,
        "http.404",
        "Resource not found.",
        json!({}),
    )
}

pub(crate) async fn check_eligibility(
    tx: &mut AnyTransaction<'_>,
    node: &NodeRow,
    enabled: bool,
) -> laravel::Result<Option<Answer>> {
    if node.status != "active" {
        return Ok(Some(reject(
            StatusCode::CONFLICT,
            "metrics.exporter_node_inactive",
            "Metrics exporters require an active Node.",
        )));
    }
    if node.platform != "linux" {
        return Ok(Some(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "metrics.platform_unsupported",
            "Metrics exporters require Linux.",
        )));
    }
    if !enabled {
        let has_metrics = tx
            .query("select id from node_roles where node_id = ? and role = 'metrics' limit 1")
            .bind(node.id)
            .scalar::<i64>()
            .await?
            .is_some();
        if has_metrics {
            return Ok(Some(reject(
                StatusCode::UNPROCESSABLE_ENTITY,
                "node.role_conflict",
                "The metrics node exporter cannot be disabled.",
            )));
        }
    }
    if !node.managed_eligible() {
        return Ok(Some(reject(
            StatusCode::CONFLICT,
            "metrics.exporter_node_ineligible",
            "Metrics exporters require managed WireGuard SSH access.",
        )));
    }
    Ok(None)
}

async fn current_preference(
    tx: &mut AnyTransaction<'_>,
    node_id: i64,
) -> laravel::Result<Option<String>> {
    tx.query(
        "select value from settings where scope_type = 'node' and scope_id = ?
         and key = ? and is_secret = 0",
    )
    .bind(node_id)
    .bind(PREFERENCE_KEY)
    .scalar::<String>()
    .await
}

async fn has_open_metrics_transition(tx: &mut AnyTransaction<'_>) -> laravel::Result<bool> {
    let open = tx
        .query(
            "select id from operations
             where kind in ('metrics.enable', 'metrics.disable')
               and (
                   status in ('queued', 'running', 'waiting')
                   or (status = 'failed' and error_code = 'operation.timed_out' and lock_key is not null)
                   or (
                       status = 'failed'
                       and error_code = 'operation.timed_out'
                       and json_extract(state, '$.native_timeout') is not null
                       and json_extract(state, '$.native_timeout.no_run_verified_at') is null
                       and (
                           json_extract(state, '$.native_timeout.native_terminal_status') is null
                           or json_extract(state, '$.native_timeout.native_terminal_status') = 'unproven'
                       )
                   )
                   or (
                       status = 'interrupted'
                       and error_code = 'executor.result_unknown'
                       and lock_key is not null
                       and json_extract(state, '$.native_timeout') is not null
                       and json_extract(state, '$.native_timeout.no_run_verified_at') is null
                       and (
                           json_extract(state, '$.native_timeout.native_terminal_status') is null
                           or json_extract(state, '$.native_timeout.native_terminal_status') = 'unproven'
                       )
                   )
                   or (
                       status = 'failed'
                       and error_code = 'operation.timed_out'
                       and json_extract(state, '$.native_cancel_requested_at') is not null
                       and unixepoch(json_extract(state, '$.native_cancel_requested_at')) > unixepoch('now', '-15 minutes')
                   )
               )
             limit 1",
        )
        .scalar::<i64>()
        .await?;
    Ok(open.is_some())
}

fn scrape_wait(address: &str, enabled: bool) -> Value {
    let script = if enabled {
        r#"until body=$(curl -fs "$1") && printf %s "$body" | grep -qF -- "$2"; do sleep 1; done; printf %s "$body""#
    } else {
        r#"until body=$(curl -fs "$1") && ! printf %s "$body" | grep -qF -- "$2"; do sleep 1; done; printf %s "$body""#
    };
    json!([
        "timeout",
        "60",
        "sh",
        "-c",
        script,
        "scrape-wait",
        "http://127.0.0.1:9090/api/v1/targets?state=active",
        format!("\"{address}:9100\""),
    ])
}

/// Public listener pre-check: returns whether Caddy contributions for `node_id` are needed.
pub(crate) async fn needs_caddy_contributions(node_id: i64) -> laravel::Result<bool> {
    let mut tx = gateway_db()?.begin().await?;
    let active_metrics = tx
        .query(
            "select r.id from node_roles r join nodes n on n.id = r.node_id
             where r.role = 'metrics' and r.status = 'active' and n.status = 'active' limit 1",
        )
        .scalar::<i64>()
        .await?
        .is_some();
    if !active_metrics {
        return Ok(false);
    }
    let roles = tx
        .query("select node_id, role, status, failed_step from node_roles")
        .select_as::<RoleRow>()
        .await?;
    Ok(node_expects_caddy(&roles, node_id))
}

pub(crate) async fn commit(
    request_id: &str,
    _caller: i64,
    identity: Option<Replay>,
    request: Request,
    enabled: bool,
) -> laravel::Result<Answer> {
    let kind = if enabled { ENABLE_KIND } else { DISABLE_KIND };
    let preference = if enabled { "enabled" } else { "disabled" };
    let expected_previous = if enabled { "disabled" } else { "enabled" };

    let writer = engine::WRITER.lock().await;
    let mut tx = gateway_db()?.begin().await?;
    tx.query("update operations set sequence = sequence where 0")
        .statement()
        .await?;

    if let Some(identity) = &identity
        && let Some(answer) = operation_replay_receipt(&mut tx, kind, identity, request_id).await?
    {
        return Ok(answer);
    }

    let Some(node) = load_node(&mut tx, request.node_id).await? else {
        return Ok(missing_node());
    };
    if let Some(denied) = check_eligibility(&mut tx, &node, enabled).await? {
        return Ok(denied);
    }

    let assignments = tx
        .query(
            "select r.id, r.node_id, r.status
             from node_roles r join nodes n on n.id = r.node_id
             where r.role = 'metrics' and r.status = 'active' and n.status = 'active'
             order by r.id limit 2",
        )
        .select_as::<MetricsAssignment>()
        .await?;
    if assignments.len() > 1 {
        return Ok(reject(
            StatusCode::CONFLICT,
            "metrics.assignment_drift",
            "Exporter changes require one Metrics owner.",
        ));
    }
    let metrics_assignment = assignments.into_iter().next();
    let metrics_node = match &metrics_assignment {
        Some(a) => load_node(&mut tx, a.node_id).await?,
        None => None,
    };

    let any_metrics_role = tx
        .query("select id from node_roles where role = 'metrics' limit 1")
        .scalar::<i64>()
        .await?
        .is_some();
    let prev_pref = current_preference(&mut tx, node.id).await?;
    let local = rust_exporter_preference_enabled()
        && metrics_node.is_none()
        && !any_metrics_role
        && node.managed_eligible()
        && prev_pref.as_deref() == Some(expected_previous)
        && !has_open_metrics_transition(&mut tx).await?;

    tx.query(
        "insert into settings (scope_type, scope_id, key, value, is_secret, created_at, updated_at)
         values ('node', ?, ?, ?, 0, datetime('now'), datetime('now'))
         on conflict(scope_type, scope_id, key) do update
         set value = excluded.value, is_secret = 0, updated_at = excluded.updated_at",
    )
    .bind(node.id)
    .bind(PREFERENCE_KEY)
    .bind(preference)
    .statement()
    .await?;

    let ssh_execution = match firewall_swamp::ssh_input(&mut tx, node.id).await? {
        Ok(ssh) => ssh,
        Err(answer) => return Ok(answer),
    };
    let target_ip = node.wireguard_ip.as_deref().unwrap_or_default();

    let (runtime, service) = if let (Some(assignment), Some(metrics)) =
        (&metrics_assignment, &metrics_node)
    {
        let metrics_ssh = match firewall_swamp::ssh_input(&mut tx, metrics.id).await? {
            Ok(ssh) => ssh,
            Err(answer) => return Ok(answer),
        };
        let roles = tx
            .query("select node_id, role, status, failed_step from node_roles")
            .select_as::<RoleRow>()
            .await?;
        let active_nodes = tx
                .query(
                    "select id, name, status, platform, architecture, user, wireguard_ip, ssh_host_fingerprint
                     from nodes where status = 'active' order by id",
                )
                .select_as::<NodeRow>()
                .await?;
        let mut targets = Vec::new();
        let mut service_nodes = Vec::new();
        for candidate in &active_nodes {
            let Some(selected) = exporter_selected(&mut tx, &roles, metrics.id, candidate).await?
            else {
                continue;
            };
            if selected
                && let Some(addr) = candidate
                    .wireguard_ip
                    .as_deref()
                    .filter(|ip| ip.parse::<Ipv4Addr>().is_ok())
            {
                targets.push(Target {
                    name: candidate.name.clone(),
                    address: addr.to_owned(),
                });
            }
            service_nodes.push(service_metrics_node(&mut tx, &roles, candidate, selected).await?);
        }
        targets.sort_by(|a, b| a.name.cmp(&b.name));

        let gateway_ip = role_input::resolve_gateway(&mut tx)
            .await?
            .ok()
            .and_then(|g| g.wireguard_ip)
            .filter(|ip| ip.parse::<Ipv4Addr>().is_ok());
        let (orbit_home, checkout, web) = gateway_paths();
        let root_pem = std::fs::read_to_string(orbit_home.join("ca/root.pem")).ok();
        let prometheus_config = render::render_prometheus(
            &targets,
            &service_nodes,
            gateway_ip.as_deref(),
            root_pem.as_deref(),
        )?;

        let runtime = json!({
            "assignment_id": assignment.id,
            "ssh_execution": metrics_ssh,
            "configuration": prometheus_config,
        });

        let target_service_node = service_metrics_node(&mut tx, &roles, &node, enabled).await?;
        let target_conn = match connection_for_node(&mut tx, &node).await? {
            Ok(c) => c,
            Err(answer) => return Ok(answer),
        };
        let contributions: BTreeMap<i64, Contributions> = request.caddy.into_iter().collect();
        let caddy_pub = if node_expects_caddy(&roles, node.id) {
            let config = catalog_config(&checkout, &web, &orbit_home);
            let empty_certs = RoleCertificatePlan {
                leaves: Vec::new(),
                withdrawals: Vec::new(),
            };
            match caddy_publication_for_node(&mut tx, &node, config, &contributions, &empty_certs)
                .await?
            {
                Ok(pub_input) => Some(pub_input),
                Err(answer) => return Ok(answer),
            }
        } else {
            None
        };
        let metrics_ip = metrics.wireguard_ip.as_deref().unwrap_or_default();
        let service = render::for_exporter(
            metrics_ip,
            &target_service_node,
            &target_conn,
            enabled,
            caddy_pub,
        );
        (runtime, service)
    } else {
        (Value::Null, Value::Null)
    };

    let input = json!({
        "exporter_node_id": node.id,
        "enabled": enabled,
        "ssh_execution": ssh_execution,
        "exporter_address": target_ip,
        "metrics_address": metrics_node.as_ref().and_then(|m| m.wireguard_ip.as_deref()),
        "runtime": runtime,
        "scrape_wait": scrape_wait(target_ip, enabled),
        "service": service,
    });

    let target_id = metrics_node.as_ref().map_or(node.id, |m| m.id);
    let now = engine::now();
    let id = tx
        .query(
            "insert into operations
             (operation_version, kind, target_type, target_id, node_id, input, state, status, sequence, attempts,
              triggered_by, request_id, idempotency_key, idempotency_fingerprint, lock_key, created_at, updated_at)
             values (1, ?, 'metrics', ?, ?, ?, '[]', 'queued', 1, 0, 'operator', ?, ?, ?, null, ?, ?) returning id",
        )
        .bind(kind)
        .bind(target_id)
        .bind(node.id)
        .bind(input.to_string())
        .bind(request_id)
        .bind(identity.as_ref().map(|r| r.key.as_str()))
        .bind(identity.as_ref().map(|r| r.fingerprint.as_str()))
        .bind(&now)
        .bind(&now)
        .insert_returning_id()
        .await?
        .ok_or_else(|| engine::fail("missing Metrics exporter operation ID"))?;

    if local {
        let observed = current_preference(&mut tx, node.id).await?;
        if observed.as_deref() != Some(preference) {
            return Err(engine::fail(
                "The exporter preference readback differed from admission.",
            ));
        }
        let created_ms = tx
            .query("select cast(round(unixepoch(created_at, 'subsec') * 1000) as integer) from operations where id = ?")
            .bind(id)
            .scalar::<i64>()
            .await?
            .unwrap_or_else(engine::now_ms);
        let state = json!({
            "engine": {
                "observed_preference": preference,
                "owner": "rust",
                "local_plan": metrics_exporter::METRICS_EXPORTER,
                "deadline_ms": created_ms + ADMISSION_BUDGET_SECONDS * 1000,
                "budget_seconds": ADMISSION_BUDGET_SECONDS,
                "start_pending": true,
            },
            "swamp_run_id": format!("engine-{id}"),
        });
        tx.query("update operations set state = ? where id = ?")
            .bind(state.to_string())
            .bind(id)
            .statement()
            .await?;
    } else {
        let workflow = if enabled {
            "operation-metrics-exporter-enable"
        } else {
            "operation-metrics-exporter-disable"
        };
        public_http::stage_native_start(
            &mut tx,
            id,
            &json!({"swamp_start": {"key": format!("operation:{id}"), "workflow": workflow}}),
        )
        .await?;
    }

    crate::firewall_notices::operation(&mut tx, id, true, true).await?;
    let answer = public_http::accepted_operation(&mut tx, id, false, request_id).await?;
    tx.commit().await?;
    drop(writer);

    if local && let Err(error) = engine::publish_start(id).await {
        tracing::warn!(operation = id, %error, "Metrics exporter start remains pending");
    }

    Ok(answer)
}
