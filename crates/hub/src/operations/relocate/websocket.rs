//! The `websocket` (Reverb) playbook. The target's listener applies the websocket registry and waits for it, then each
//! attached Instance rebinds to the listener it now reaches, before the source's Reverb goes.

use futures::future::BoxFuture;
use orbit_proto::action;
use serde_json::{Map, Value, json};

use super::{Admission, Movement, Playbook, busy};
use crate::{
    api::ApiResult,
    db::{self, websockets},
    operations::{
        self, JobError, JobResult, attach, db_err, load_step, record_step, step_order_id,
    },
};

pub(super) struct Websocket;

impl Playbook for Websocket {
    fn role(&self) -> &'static str {
        "websocket"
    }

    /// Refuses while a websocket binding changes or another Operation holds an attached Instance; records the active
    /// attached Instances as `instance_ids`.
    fn admit<'a>(
        &'a self,
        admission: Admission<'a>,
    ) -> BoxFuture<'a, ApiResult<Map<String, Value>>> {
        Box::pin(async move {
            let active = websockets::active_attached_instances().await?;
            if websockets::binding_change_running().await?
                || active.iter().any(|&id| {
                    admission
                        .state
                        .locks
                        .held_by_other(&operations::instances::instance_key(id), None)
                })
            {
                return Err(busy());
            }
            let mut fields = Map::new();
            if !active.is_empty() {
                fields.insert("instance_ids".into(), json!(active));
            }
            Ok(fields)
        })
    }

    fn transfer<'a>(&'a self, m: &'a Movement) -> BoxFuture<'a, JobResult> {
        Box::pin(async move {
            let order = step_order_id(action::WEBSOCKET_LISTENER, "role-websocket");
            let registry = crate::api::websockets::configure_listener(
                m.state.clone(),
                m.to.clone(),
                order,
                true,
            )
            .await?;
            rebind_instances(m, false).await?;
            Ok(registry)
        })
    }

    fn rollback<'a>(&'a self, m: &'a Movement) -> BoxFuture<'a, Result<(), JobError>> {
        Box::pin(rebind_instances(m, true))
    }
}

/// Rebinds each attached Instance that reached the source's listener to the target's, or (`rollback`) back to the
/// listener it had. Each Instance records `instance.<id>.binding` before its order, so a rollback restores only the
/// Instances the transfer began to switch.
async fn rebind_instances(m: &Movement, rollback: bool) -> Result<(), JobError> {
    if m.instance_ids.is_empty() {
        return Ok(());
    }
    let previous = websockets::node_records().await.map_err(db_err)?;
    let mut next = websockets::node_record(&m.to)
        .await
        .map_err(db_err)?
        .into_iter()
        .collect::<Vec<_>>();
    next.extend(previous.iter().filter(|n| n.node != m.from).cloned());
    next.sort_by(|a, b| a.node.cmp(&b.node));
    let mut failure = None;
    for &id in &m.instance_ids {
        let began = format!("instance.{id}.binding");
        let started = load_step(&began).await?.is_some();
        if rollback && !started {
            continue;
        }
        let instance = db::instances::get(id)
            .await
            .map_err(db_err)?
            .ok_or_else(|| format!("Instance {id} was removed during relocation"))?;
        // The worker side of a split Instance picks a listener of its own.
        let sides = std::iter::once(&instance.node).chain(&instance.worker_node);
        let stays = |side: &String| {
            attach::listener_for(side, &previous).is_some_and(|listener| listener.node != m.from)
        };
        if !started && sides.into_iter().all(stays) {
            continue;
        }
        let listeners = if rollback { &previous } else { &next };
        record_step(&began, &json!({})).await?;
        let tag = if rollback { "restore" } else { "switch" };
        if let Err(error) =
            attach::rebind_websocket(&m.state, &instance, listeners, &format!("{tag}-{id}")).await
        {
            if !rollback {
                return Err(error);
            }
            failure.get_or_insert(error);
        }
    }
    failure.map_or(Ok(()), Err)
}
