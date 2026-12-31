//! Moves a node role from its source to a target as one durable Operation. The shared engine here owns the lifecycle:
//! it prepares the target, commits the handoff, then retires the source; on a failure before the handoff it rolls the
//! target back. Each movable role adds a [`Playbook`] in its own file and one line in [`PLAYBOOKS`]; the engine calls
//! its hooks at fixed points. The cutover is recorded with its database changes, and agent orders have stable IDs
//! across a Hub restart.
//!
//! Recorded steps, in order: `target.preparing`, the playbook's own steps, `cutover` (or `target.rollback` when the
//! preparation failed), the playbook's fence steps, then `source.removed`.
//!
//! An [exclusive](Playbook::exclusive) role never has two `active` holders: its cutover takes the source out of
//! `active` in the same transaction that makes the target `active`, and the transaction checks it.

mod app_dev;
mod app_prod;
mod bus;
mod database;
mod dns;
mod ingress;
pub(crate) mod nats;
mod vpn;
mod websocket;

use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use orbit_proto::action;
use serde_json::{Map, Value, json};

use super::{
    JobError, JobResult, Resumed, app_role_added, app_role_removed, cancel, db_err, install_role,
    load_step, rebind_bridge_into, record_step, require_online, role_remove_params,
    role_remove_unchanged_refusal, send_step,
};
use crate::{
    AppState,
    api::{ApiError, ApiResult},
    db::{self, Operation},
    locks::Claim,
};
use orbit_hub_core::firewall::paths;

pub use orbit_hub_core::operations::kinds::ROLE_RELOCATE as KIND;

/// Every role a relocation knows, one line per playbook. A role whose playbook [admits](Playbook::admits) nothing only
/// finishes relocations admitted before.
static PLAYBOOKS: &[&dyn Playbook] = &[
    &websocket::Websocket,
    &ingress::Ingress,
    &app_dev::AppDev,
    &app_prod::AppProd,
    &database::Database,
    &nats::Nats,
    &bus::Bus,
    &vpn::Vpn,
    &dns::Dns,
    &Hub,
];

const CUTOVER: &str = "cutover";
const PREPARING: &str = "target.preparing";
const ROLLBACK: &str = "target.rollback";
/// The ways of a role that moves from node to node are open.
const OPENED: &str = "paths.opened";
const REMOVED: &str = "source.removed";

/// What one role does at each point of the shared relocation lifecycle. Every hook but [`Self::role`] has a default
/// that does nothing role-specific, so a playbook implements only what its role needs.
///
/// The engine runs, in order: [`Self::admit`] at the request; [`Self::open`] before either node changes; `role.add` on the target, then
/// [`Self::transfer`] and
/// [`Self::verify`]; [`Self::cutover`] inside the cutover transaction; then [`Self::retire`], which runs
/// [`Self::fence`] before it removes the role from the source. A failure before the cutover runs [`Self::rollback`]
/// before the role leaves the target. Each hook may run again after a Hub restart, so it records its own steps and
/// sends orders with stable step names.
pub(crate) trait Playbook: Sync {
    /// The role this playbook moves.
    fn role(&self) -> &'static str;

    /// Whether a new request may move this role. A playbook that admits nothing only resumes relocations admitted
    /// before.
    fn admits(&self) -> bool {
        true
    }

    /// Whether a new request may continue a relocation of this role that failed after its cutover: the target keeps
    /// the role and the request moves what is still on the source, then retires it.
    fn continues(&self) -> bool {
        false
    }

    /// Whether this relocation is the one way to move a role protected from generic mutation
    /// ([`orbit_proto::IMMUTABLE_ROLES`]). `node:role:relocate` skips the generic refusal for it only; `node:role:add`
    /// and `node:role:remove` still refuse the role.
    fn overrides_immutability(&self) -> bool {
        false
    }

    /// Whether the role's one `node_roles` row moves from the source to the target at the cutover, instead of the
    /// target holding its own `pending` row meanwhile: SQLite keeps a singleton such as `nats` or `bus` on one row
    /// (`node_roles_single_nats`, `node_roles_single_bus`). A continuation then names a source that no longer holds the
    /// role.
    fn moves_row(&self) -> bool {
        false
    }

    /// Whether the source may be the local agentless serving Hub (`ORBIT_SERVING_NODE`): the playbook runs the source's
    /// side in-process there. Any other agentless source is refused.
    fn local_agentless_source(&self) -> bool {
        false
    }

    /// Whether the engine puts the role on the target with [`Self::install`] (by default `role.add`) while it prepares,
    /// and takes it off with `role.remove` in a rollback, once an order may have reached the target. A
    /// playbook that stages its target itself answers false: the engine then never sends either order, so a rollback
    /// cannot remove what the target held before.
    fn installs_role(&self) -> bool {
        true
    }

    /// Whether the role never has two `active` holders, not even for the cutover: the playbook's [`Self::cutover`]
    /// takes the source out of `active`, and the cutover transaction fails when more than one holder is `active`.
    fn exclusive(&self) -> bool {
        false
    }

    /// What the relocation holds besides both nodes for its whole run, such as the sends of a fleet-wide record.
    fn claim<'a>(
        &'a self,
        _movement: &'a Movement,
    ) -> BoxFuture<'a, Result<Option<Claim>, JobError>> {
        Box::pin(async { Ok(None) })
    }

    /// Checks the role-specific preconditions inside the admission transaction and answers the fields it adds to the
    /// Operation's input.
    fn admit<'a>(
        &'a self,
        _admission: Admission<'a>,
    ) -> BoxFuture<'a, ApiResult<Map<String, Value>>> {
        Box::pin(async { Ok(Map::new()) })
    }

    /// Opens every way that the relocation leads over to the two nodes, or takes its turn there, before it changes anything on them. The
    /// engine keeps the admission until the Operation ended, also over a Hub restart: neither node gets strict access while the role is
    /// between them. A resumed relocation without that admission does it again, so it answers none once it must not wait any more. By
    /// default the steps of the playbook open what they use themselves.
    fn open<'a>(
        &'a self,
        _movement: &'a Movement,
    ) -> BoxFuture<'a, Result<Option<paths::Admission>, JobError>> {
        Box::pin(async { Ok(None) })
    }

    /// Puts the role on the target. Answers the result's `target`. By default the target's `role.add`.
    fn install<'a>(&'a self, movement: &'a Movement) -> BoxFuture<'a, JobResult> {
        Box::pin(movement.add_role())
    }

    /// Moves the role's work to the target once the target has the role. Answers the result's `registry`.
    fn transfer<'a>(&'a self, _movement: &'a Movement) -> BoxFuture<'a, JobResult> {
        Box::pin(async { Ok(Value::Null) })
    }

    /// Proves the target serves the role before the cutover. Answers the result's `watch`, or null for none.
    fn verify<'a>(&'a self, _movement: &'a Movement) -> BoxFuture<'a, JobResult> {
        Box::pin(async { Ok(Value::Null) })
    }

    /// The role's own database changes, committed with the cutover.
    fn cutover<'a>(
        &'a self,
        _movement: &'a Movement,
        _now: DateTime<Utc>,
    ) -> BoxFuture<'a, laravel::Result<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Takes the source out of service after the cutover, while its role is still active.
    fn fence<'a>(&'a self, _movement: &'a Movement) -> BoxFuture<'a, Result<(), JobError>> {
        Box::pin(async { Ok(()) })
    }

    /// Removes the role from the source after the cutover. Answers the result's `source`.
    fn retire<'a>(&'a self, movement: &'a Movement) -> BoxFuture<'a, JobResult> {
        Box::pin(movement.retire_source())
    }

    /// Undoes [`Self::transfer`] after a failure before the cutover, before the role leaves the target.
    fn rollback<'a>(&'a self, _movement: &'a Movement) -> BoxFuture<'a, Result<(), JobError>> {
        Box::pin(async { Ok(()) })
    }
}

/// The Hub's role stays on its serving host: no new request moves it. A relocation admitted before Hub moves were
/// refused still finishes its handoff after a Hub restart instead of failing mid-cutover.
struct Hub;

impl Playbook for Hub {
    fn role(&self) -> &'static str {
        orbit_proto::LEGACY_HUB_ROLE
    }

    fn admits(&self) -> bool {
        false
    }
}

/// What a playbook's [`Playbook::admit`] reads: the current source and target, inside the admission transaction.
#[derive(Clone, Copy)]
pub(crate) struct Admission<'a> {
    pub state: &'a AppState,
    pub source: &'a db::Node,
    pub target: &'a db::Node,
}

fn playbook(role: &str) -> Option<&'static dyn Playbook> {
    PLAYBOOKS.iter().copied().find(|p| p.role() == role)
}

/// The playbook of a role a new `node:role:relocate` request may move.
pub(crate) fn admitting(role: &str) -> Option<&'static dyn Playbook> {
    playbook(role).filter(|p| p.admits())
}

/// The roles a new `node:role:relocate` request may move, in registry order.
pub(crate) fn relocatable() -> Vec<&'static str> {
    PLAYBOOKS
        .iter()
        .filter(|p| p.admits())
        .map(|p| p.role())
        .collect()
}

/// The Operation input of an admitted relocation of `playbook`'s role: `role`, `from` and the playbook's own fields.
pub(crate) async fn input(
    playbook: &'static dyn Playbook,
    admission: Admission<'_>,
) -> ApiResult<Value> {
    let mut input = json!({"role": playbook.role(), "from": admission.source.name});
    for (field, value) in playbook.admit(admission).await? {
        input[field] = value;
    }
    Ok(input)
}

/// The step a continuing relocation starts from: its target took the role in an earlier relocation's cutover.
const CONTINUED: &str = "continued";

/// Whether a request to move `role` from `source` to `target`, which already holds it `active`, continues an earlier
/// relocation: its playbook [continues](Playbook::continues) and the last relocation between the two nodes failed. A
/// relocation that fails before its cutover takes the role off the target again (or leaves it `failed`), so an `active`
/// target means it failed after the cutover: the target serves the role while the source still holds it.
pub(crate) async fn continuing(
    playbook: &'static dyn Playbook,
    source: &str,
    target: &str,
) -> ApiResult<bool> {
    if !playbook.continues() {
        return Ok(false);
    }
    let Some(last) = db::last_role_relocation(source, target, playbook.role()).await? else {
        return Ok(false);
    };
    Ok(last.status == db::Status::Failed)
}

/// Records, with a continuing relocation's Operation, that its target already took the role: the job starts from the
/// source's retirement and never adds the role again nor rolls the target back.
pub(crate) async fn record_continued(op: &Operation) -> laravel::Result<()> {
    let now = Utc::now();
    let result = json!({"role": op.input["role"], "from": op.input["from"], "to": op.node, "continued": true});
    db::put_operation_step(op.id, CONTINUED, &json!({}), now).await?;
    db::put_operation_step(op.id, CUTOVER, &result, now).await
}

/// Another Operation owns what the relocation would move.
pub(crate) fn busy() -> ApiError {
    ApiError::conflict(
        "operation.target_busy",
        "Another Operation owns this target.",
    )
}

pub(super) fn resume(state: &AppState, op: &Operation) -> Option<Resumed> {
    let role = op.input["role"].as_str()?;
    let from = op.input["from"].as_str()?;
    if playbook(role).is_none() || from == op.node {
        return None;
    }
    let job_fut: super::Job = Box::pin(job(state.clone(), op.clone()));
    Some(Resumed::from(job_fut))
}

/// The calling Operation holds exclusive Hub FIFO ownership of the source and target nodes.
pub async fn job(state: AppState, op: Operation) -> JobResult {
    let movement = Movement::of(state, &op)?;
    // A queued relocation defers recording `continued` or marking the target role `pending` until
    // exclusive Hub FIFO ownership is acquired (both on initial wait and after a Hub restart). A playbook that
    // moves the role's one row at the cutover ([`Playbook::moves_row`]) gives the target no `pending` row.
    if load_step(CUTOVER).await?.is_none() && load_step(ROLLBACK).await?.is_none() {
        if op.input["continued"] == Value::Bool(true) {
            record_continued(&op).await.map_err(db_err)?;
        } else if !movement.playbook.moves_row()
            && db::get_role(&op.node, movement.playbook.role())
                .await
                .map_err(db_err)?
                .is_none()
        {
            db::set_role(&op.node, movement.playbook.role(), "pending", Utc::now())
                .await
                .map_err(db_err)?;
        }
    }
    // What the playbook holds besides both nodes, such as every VPN send while the hub moves.
    let _held = movement.playbook.claim(&movement).await?;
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
    result["source"] = cancel::settling(movement.playbook.retire(&movement)).await?;
    Ok(result)
}

/// One relocation, rebuilt from its Operation's input.
pub(crate) struct Movement {
    playbook: &'static dyn Playbook,
    state: AppState,
    /// The relocation's Operation.
    id: uuid::Uuid,
    /// The Operation's whole input, with the fields the playbook's [`Playbook::admit`] added.
    input: Value,
    role: &'static str,
    from: String,
    to: String,
    route_ids: Vec<i64>,
    instance_ids: Vec<i64>,
    /// The database servers a `database` relocation moves, in order.
    server_ids: Vec<i64>,
    /// The server an earlier failed `database` relocation switched to the target without finishing its move: its
    /// transfer plan and the address it switched to.
    switched: Value,
    /// The source is the local agentless serving Hub: it has no agent to be online, and the playbook acts on it
    /// in-process.
    local_source: bool,
}

impl Movement {
    fn of(state: AppState, op: &Operation) -> Result<Self, JobError> {
        let role = op.input["role"].as_str().ok_or("relocation has no role")?;
        let playbook = playbook(role).ok_or("relocation role has no playbook")?;
        let from = op.input["from"]
            .as_str()
            .ok_or("relocation has no source")?;
        Ok(Self {
            playbook,
            state,
            id: op.id,
            input: op.input.clone(),
            role: playbook.role(),
            from: from.to_owned(),
            to: op.node.clone(),
            route_ids: ids(&op.input, "route_ids"),
            instance_ids: ids(&op.input, "instance_ids"),
            server_ids: ids(&op.input, "server_ids"),
            switched: op.input["switched"].clone(),
            local_source: op.input["local_source"].as_bool().unwrap_or(false),
        })
    }

    async fn prepare(&self) -> JobResult {
        let Self {
            state,
            role,
            from,
            to,
            ..
        } = self;
        if load_step(PREPARING).await?.is_none() {
            if !self.local_source {
                require_online(state, from).await?;
            }
            require_online(state, to).await?;
        }
        // Before the first step: a resumed job may reach neither node while the fleet is between the two.
        self.take_turn().await?;
        record_step(PREPARING, &json!({})).await?;
        let target = if self.playbook.installs_role() {
            self.playbook.install(self).await?
        } else {
            Value::Null
        };
        let registry = self.playbook.transfer(self).await?;
        let watch = self.playbook.verify(self).await?;
        let mut result =
            json!({"role": role, "from": from, "to": to, "target": target, "registry": registry});
        if !watch.is_null() {
            result["watch"] = watch;
        }
        db::transaction(async |_| {
            let now = Utc::now();
            self.playbook.cutover(self, now).await?;
            if self.playbook.moves_row() {
                db::delete_role(from, role).await?;
            }
            db::set_role(to, role, "active", now).await?;
            if self.playbook.exclusive() {
                ensure_one_active(role).await?;
            }
            record_step(CUTOVER, &result)
                .await
                .map_err(laravel::Error::msg)
        })
        .await
        .map_err(db_err)?;
        if *role == "app-dev" {
            orbit_hub_core::extensions::reconcile_enabled_runtimes().await;
        }
        Ok(result)
    }

    /// Does [`Playbook::open`] unless the admission is on record, which alone says that the relocation has it: a Hub of an earlier release
    /// left none for all that it did, and a relocation that another one continues gave its own back.
    async fn take_turn(&self) -> Result<(), JobError> {
        if load_step(db::firewall::ADMITTED).await?.is_none()
            && let Some(admission) = self.playbook.open(self).await?
        {
            admission.lasts().await?;
        }
        Ok(())
    }

    /// [`Playbook::open`] of a role whose ports move with it, with what the move takes `beside` them.
    async fn open_role(
        &self,
        beside: &[paths::Opening],
    ) -> Result<Option<paths::Admission>, JobError> {
        let nodes = (self.from.as_str(), self.to.as_str());
        let opened = paths::open_moving_role(&self.state, OPENED, self.role, nodes, beside).await?;
        Ok(Some(opened))
    }

    /// The shared target preparation every playbook's [`Playbook::install`] runs by default: `role.add` on the target.
    async fn add_role(&self) -> JobResult {
        let Self {
            state, role, to, ..
        } = self;
        let mut target = install_role(state, to, role).await?;
        orbit_redact::redact_command_output(action::ROLE_ADD, &mut target);
        app_role_added(state, to, role, &mut target).await?;
        Ok(target)
    }

    async fn rollback(&self, mut error: JobError) -> JobResult {
        let rollback = cancel::settling(async {
            if load_step(PREPARING).await?.is_none() {
                return Ok(());
            }
            self.playbook.rollback(self).await?;
            // Its install is the first order that the target gets. Without one there is nothing to take off, and a
            // `role.remove` would clean up a host that the relocation never touched.
            if !self.playbook.installs_role()
                || !db::order_transports::may_have_reached(self.id, &self.to)
                    .await
                    .map_err(db_err)?
            {
                return Ok(());
            }
            let mut out = send_step(
                &self.state,
                &self.to,
                action::ROLE_REMOVE,
                "rollback-target",
                role_remove_params(self.role, false),
            )
            .await?;
            app_role_removed(&self.state, &self.to, self.role, &out).await?;
            rebind_bridge_into(&self.state, &self.to, self.role, &mut out).await?;
            Ok::<(), JobError>(())
        })
        .await;
        // The target held no role before the relocation. A clean rollback leaves nothing on it, so its pending row
        // goes: a `failed` row left behind would block `node:converge` and a retry. Only a rollback that may have
        // left the role on the host keeps it, `failed`, for an operator to remove.
        match rollback {
            // The source keeps a moved row, or has it again.
            Ok(()) if self.playbook.moves_row() => {}
            Ok(()) => db::delete_role(&self.to, self.role).await.map_err(db_err)?,
            Err(cleanup) if self.playbook.moves_row() => {
                error =
                    error.map_message(|text| format!("{text}. Target cleanup failed: {cleanup}"));
            }
            Err(cleanup) => {
                error =
                    error.map_message(|text| format!("{text}. Target cleanup failed: {cleanup}"));
                db::fail_role_removal(&self.to, self.role, Utc::now())
                    .await
                    .map_err(db_err)?;
            }
        }
        Err(error)
    }

    /// The shared source retirement every playbook's [`Playbook::retire`] runs by default.
    async fn retire_source(&self) -> JobResult {
        let Self {
            state, role, from, ..
        } = self;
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
        self.playbook.fence(self).await?;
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
        app_role_removed(state, from, role, &out).await?;
        db::transaction(async |_| {
            db::delete_role(from, role).await?;
            record_step(REMOVED, &out)
                .await
                .map_err(laravel::Error::msg)
        })
        .await
        .map_err(db_err)?;
        // The source's bridge may be gone: its services stop binding an address that no longer exists.
        rebind_bridge_into(state, from, role, &mut out).await?;
        Ok(out)
    }
}

/// Fails the cutover transaction when more than one node holds `role` `active`.
async fn ensure_one_active(role: &str) -> laravel::Result<()> {
    let active = db::sql("SELECT COUNT(*) FROM node_roles WHERE role = ?1 AND status = 'active'")?
        .bind(role)
        .scalar::<i64>()
        .await?
        .unwrap_or(0);
    if active > 1 {
        return Err(laravel::Error::msg(format!(
            "role.relocate_overlap: {active} nodes would hold role {role} active"
        )));
    }
    Ok(())
}

fn ids(input: &Value, field: &str) -> Vec<i64> {
    input[field]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_i64)
        .collect()
}
