//! Prepare the target, commit the handoff, then retire the source. The cutover is recorded
//! with its database changes, and agent orders have stable IDs across a Gateway restart.

use chrono::Utc;
use orbit_proto::action;
use serde_json::{Value, json};

use super::{
    JobError, JobResult, Resumed, attach, cancel, db_err, install_role, load_step, record_step,
    require_online, role_remove_params, role_remove_unchanged_refusal, send_step, step_order_id,
};
use crate::{
    AppState,
    api::routes as route_api,
    db::{self, Operation, routes, websockets},
    locks::ResourceKind,
};

pub use orbit_gateway_core::operations::kinds::ROLE_RELOCATE as KIND;
/// Roles a new `node:role:relocate` request may move. Hub (`gateway`) stays on its serving host.
pub const RELOCATABLE: &[&str] = &["websocket", "ingress"];
/// Roles whose already-admitted relocation still resumes after a Gateway restart. A `gateway` relocation
/// admitted before Hub moves were refused finishes its handoff instead of failing mid-cutover.
const RESUMABLE: &[&str] = &["gateway", "websocket", "ingress"];

const CUTOVER: &str = "cutover";
const PREPARING: &str = "target.preparing";
const ROLLBACK: &str = "target.rollback";
const REMOVED: &str = "source.removed";

pub(super) fn resume(state: &AppState, op: &Operation) -> Option<Resumed> {
    let role = op.input["role"].as_str()?;
    let from = op.input["from"].as_str()?;
    if !RESUMABLE.contains(&role) || from == op.node {
        return None;
    }
    let claim = state
        .locks
        .try_claim_all(ResourceKind::Node, &[from.to_owned(), op.node.clone()])
        .ok()?;
    Some(Resumed::held(
        claim,
        Box::pin(job(state.clone(), op.clone())),
    ))
}

/// The calling Operation holds the source and target nodes ([`crate::operations::run_held`]).
pub async fn job(state: AppState, op: Operation) -> JobResult {
    let role = op.input["role"].as_str().ok_or("relocation has no role")?;
    let from = op.input["from"]
        .as_str()
        .ok_or("relocation has no source")?;
    let to = &op.node;
    let route_ids = ids(&op.input, "route_ids");
    let instance_ids = ids(&op.input, "instance_ids");
    let movement = Movement {
        state: &state,
        role,
        from,
        to,
        route_ids: &route_ids,
        instance_ids: &instance_ids,
    };
    let mut result = match load_step(CUTOVER).await? {
        Some(result) => result,
        None => {
            if let Some(rollback) = load_step(ROLLBACK).await? {
                let error: JobError = serde_json::from_value(rollback)
                    .map_err(|_| "invalid recorded relocation failure")?;
                return movement.rollback(error).await;
            }
            match movement.prepare().await {
                Ok(result) => result,
                Err(error) => {
                    let redacted = error
                        .clone()
                        .map_message(|text| orbit_redact::redact_credentials(&text));
                    record_step(ROLLBACK, &json!(redacted)).await?;
                    return movement.rollback(error).await;
                }
            }
        }
    };
    result["source"] = cancel::settling(movement.retire()).await?;
    Ok(result)
}

fn ids(input: &Value, field: &str) -> Vec<i64> {
    input[field]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_i64)
        .collect()
}

struct Movement<'a> {
    state: &'a AppState,
    role: &'a str,
    from: &'a str,
    to: &'a str,
    route_ids: &'a [i64],
    instance_ids: &'a [i64],
}

impl Movement<'_> {
    async fn prepare(&self) -> JobResult {
        let Self {
            state,
            role,
            from,
            to,
            ..
        } = *self;
        if load_step(PREPARING).await?.is_none() {
            require_online(state, from).await?;
            require_online(state, to).await?;
        }
        record_step(PREPARING, &json!({})).await?;
        let mut target = install_role(state, to, role).await?;
        orbit_redact::redact_command_output(action::ROLE_ADD, &mut target);
        let mut registry = Value::Null;
        let mut watch = Value::Null;
        match role {
            "websocket" => {
                let order = step_order_id(action::WEBSOCKET_LISTENER, "role-websocket");
                registry = crate::api::websockets::configure_listener(
                    state.clone(),
                    to.into(),
                    order,
                    true,
                )
                .await?;
                self.rebind_instances(false).await?;
            }
            "ingress" if !self.route_ids.is_empty() => {
                let (sites, names) = self.ingress_sites(from).await?;
                let check =
                    super::current_operation().ok_or("ingress relocation has no Operation")?;
                {
                    // A previously computed full projection must reach Caddy before we stage new sites.
                    let _send = route_api::claim_send(state, to).await?;
                    record_step("target.publishing", &json!({})).await?;
                    send_step(
                        state,
                        to,
                        action::ROUTE_CADDY_CHANGE,
                        "publish",
                        json!({"sites": sites, "remove": [], "check": check}),
                    )
                    .await?;
                }
                watch = send_step(
                    state,
                    to,
                    action::ROUTE_INGRESS_WATCH,
                    "watch",
                    json!(orbit_proto::ingress::Watch { names, check }),
                )
                .await?;
            }
            _ => {}
        }
        let mut result =
            json!({"role": role, "from": from, "to": to, "target": target, "registry": registry});
        if !watch.is_null() {
            result["watch"] = watch;
        }
        db::transaction(async |_| {
            let now = Utc::now();
            for &id in self.route_ids {
                routes::move_to(id, to, now).await?;
            }
            db::set_role(to, role, "active", now).await?;
            record_step(CUTOVER, &result)
                .await
                .map_err(laravel::Error::msg)
        })
        .await
        .map_err(db_err)?;
        Ok(result)
    }

    async fn rollback(&self, mut error: JobError) -> JobResult {
        let rollback = cancel::settling(async {
            if load_step(PREPARING).await?.is_none() {
                return Ok(());
            }
            if self.role == "websocket" {
                self.rebind_instances(true).await?;
            }
            if self.role == "ingress"
                && !self.route_ids.is_empty()
                && load_step("target.publishing").await?.is_some()
            {
                self.withdraw(self.to, "unpublish-target").await?;
            }
            send_step(
                self.state,
                self.to,
                action::ROLE_REMOVE,
                "rollback-target",
                role_remove_params(self.role, false),
            )
            .await?;
            Ok::<(), JobError>(())
        })
        .await;
        // The target held no role before the relocation. A clean rollback leaves nothing on it, so its pending row
        // goes: a `failed` row left behind would block `node:converge` and a retry. Only a rollback that may have
        // left the role on the host keeps it, `failed`, for an operator to remove.
        match rollback {
            Ok(()) => db::delete_role(self.to, self.role).await.map_err(db_err)?,
            Err(cleanup) => {
                error =
                    error.map_message(|text| format!("{text}. Target cleanup failed: {cleanup}"));
                db::fail_role_removal(self.to, self.role, Utc::now())
                    .await
                    .map_err(db_err)?;
            }
        }
        Err(error)
    }

    async fn withdraw(&self, node: &str, step: &str) -> JobResult {
        send_step(
            self.state,
            node,
            action::ROUTE_CADDY_CHANGE,
            step,
            json!({"sites": [], "remove": self.route_ids}),
        )
        .await
    }

    async fn ingress_sites(&self, owner: &str) -> Result<(Vec<Value>, Vec<String>), JobError> {
        let mut sites = Vec::with_capacity(self.route_ids.len());
        let mut names = Vec::with_capacity(self.route_ids.len());
        for &id in self.route_ids {
            let route = routes::get(id)
                .await
                .map_err(db_err)?
                .filter(|r| {
                    r.node == owner
                        && r.status == "active"
                        && r.publication == "public"
                        && r.instance_id.is_none()
                        && r.upstream.is_some()
                })
                .ok_or_else(|| format!("public Route {id} changed during relocation"))?;
            sites.extend(route_api::site(&route, None)?);
            names.push(route.domain);
        }
        Ok((sites, names))
    }

    async fn retire(&self) -> JobResult {
        let Self {
            state, role, from, ..
        } = *self;
        if let Some(done) = load_step(REMOVED).await? {
            return Ok(done);
        }
        let source = db::get_role(from, role).await.map_err(db_err)?;
        if let Some(refused) = db::node_removal::role_refusal(from, role)
            .await
            .map_err(db_err)?
        {
            return Err(JobError::coded(refused.code, refused.message));
        }
        // Keep the source active while Caddy withdraws the moved sites. A failed
        // withdrawal therefore leaves a removable, active ingress role.
        if role == "ingress"
            && !self.route_ids.is_empty()
            && load_step("source.withdrawn").await?.is_none()
        {
            let (sites, _) = self.ingress_sites(self.to).await?;
            send_step(
                state,
                self.to,
                action::ROUTE_CADDY_CHANGE,
                "unmark-target",
                json!({"sites": sites, "remove": []}),
            )
            .await?;
            self.withdraw(from, "unpublish-source").await?;
            record_step("source.withdrawn", &json!({})).await?;
        }
        if !source.is_some_and(|r| r.status == "removing") {
            require_online(state, from).await?;
            if !matches!(
                db::node_seal_key(from).await.map_err(db_err)?,
                Some(Some(_))
            ) {
                return Err(JobError::coded(
                    "node.seal_key_missing",
                    "The source has no agent seal key.",
                ));
            }
            db::set_role(from, role, "removing", Utc::now())
                .await
                .map_err(db_err)?;
        }
        let mut out = match send_step(
            state,
            from,
            action::ROLE_REMOVE,
            "retire-source",
            role_remove_params(role, false),
        )
        .await
        {
            Ok(out) => out,
            Err(error) => {
                if role_remove_unchanged_refusal(error.message()) {
                    db::set_role(from, role, "active", Utc::now())
                        .await
                        .map_err(db_err)?;
                } else {
                    db::fail_role_removal(from, role, Utc::now())
                        .await
                        .map_err(db_err)?;
                }
                return Err(error);
            }
        };
        orbit_redact::redact_command_output(action::ROLE_REMOVE, &mut out);
        db::transaction(async |_| {
            db::delete_role(from, role).await?;
            record_step(REMOVED, &out)
                .await
                .map_err(laravel::Error::msg)
        })
        .await
        .map_err(db_err)?;
        Ok(out)
    }

    async fn rebind_instances(&self, rollback: bool) -> Result<(), JobError> {
        if self.instance_ids.is_empty() {
            return Ok(());
        }
        let previous = websockets::node_records().await.map_err(db_err)?;
        let mut next = websockets::node_record(self.to)
            .await
            .map_err(db_err)?
            .into_iter()
            .collect::<Vec<_>>();
        next.extend(previous.iter().filter(|n| n.node != self.from).cloned());
        next.sort_by(|a, b| a.node.cmp(&b.node));
        let mut failure = None;
        for &id in self.instance_ids {
            let began = format!("instance.{id}.binding");
            let started = load_step(&began).await?.is_some();
            if rollback && !started {
                continue;
            }
            let instance = db::instances::get(id)
                .await
                .map_err(db_err)?
                .ok_or_else(|| format!("Instance {id} was removed during relocation"))?;
            let old = attach::listener_for(&instance.node, &previous);
            if !started && old.is_some_and(|n| n.node != self.from) {
                continue;
            }
            let new = attach::listener_for(&instance.node, &next);
            let listener = if rollback { old } else { new };
            record_step(&began, &json!({})).await?;
            let tag = if rollback { "restore" } else { "switch" };
            if let Err(error) =
                attach::rebind_websocket(self.state, &instance, listener, &format!("{tag}-{id}"))
                    .await
            {
                if !rollback {
                    return Err(error);
                }
                failure.get_or_insert(error);
            }
        }
        failure.map_or(Ok(()), Err)
    }
}
