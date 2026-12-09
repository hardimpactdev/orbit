//! Records local idle sleeps and wakes a node reports on `<prefix>.agent.<node>.power`. The Gateway
//! follows with its record and also reconciles from the node-state watch if a notice was lost.
//!
//! Only the Instance's own node may report it. A notice is safe to repeat and records a wake after Conn revocation.

use futures::StreamExt as _;
use orbit_proto::{IdleSleepReply, IdleSleepRequest, PowerNotice, PowerNoticeReply, subject};

use crate::{
    AppState,
    operations::{conn, power},
};

pub async fn run(state: AppState) -> anyhow::Result<()> {
    let prefix = state.subject_prefix.clone();
    let sub = state.nats.subscribe(subject::power_all(&prefix)).await?;
    // The listener is started after Operation recovery marks interrupted holds revoking.
    let startup = state.clone();
    laravel::task::spawn(async move {
        if let Err(err) = conn::retry_revocations_after_restart(&startup).await {
            tracing::error!(%err, "load pending Conn revocations after restart");
        }
    });
    let state = &state;
    sub.for_each_concurrent(32, |msg| async move {
        if let Some(reply) = msg.reply {
            let payload =
                if let Ok(request) = serde_json::from_slice::<IdleSleepRequest>(&msg.payload) {
                    serde_json::to_vec(&idle_eligibility(state, &msg.subject, request).await)
                } else {
                    serde_json::to_vec(&answer(state, &msg.subject, &msg.payload).await)
                };
            match payload {
                Ok(payload) => {
                    if let Err(err) = state.nats.publish(reply, payload.into()).await {
                        tracing::warn!(%err, "answer a power notice");
                    }
                }
                Err(err) => tracing::error!(%err, "encode a power notice answer"),
            }
        }
    })
    .await;
    anyhow::bail!("power notice subscription ended")
}

pub(crate) async fn idle_eligibility(
    state: &AppState,
    topic: &str,
    request: IdleSleepRequest,
) -> IdleSleepReply {
    use crate::{db, operations::instances};
    let eligible = async {
        let Some(node) = subject::power_node(&state.subject_prefix, topic) else {
            return Ok(false);
        };
        let Ok(id) = i64::try_from(request.idle_instance_id) else {
            return Ok(false);
        };
        let Some(instance) = db::instances::get(id).await? else {
            return Ok(false);
        };
        if instance.node != node
            || instance.is_production()
            || instance.status != db::instances::status::ACTIVE
            || instances::busy(id, &instances::busy_kinds()).await
        {
            return Ok(false);
        }
        Ok::<_, laravel::Error>(!db::node_services::never_sleep(id).await?)
    }
    .await;
    IdleSleepReply {
        eligible: eligible.unwrap_or(false),
    }
}

/// The answer to one notice: `ok` once the record follows, or when it never can (an unknown Instance, another node's
/// Instance). A parse, revoke or database failure answers `ok: false`, so the node sends it again.
pub async fn answer(state: &AppState, subject: &str, payload: &[u8]) -> PowerNoticeReply {
    let Some(node) = subject::power_node(&state.subject_prefix, subject) else {
        return PowerNoticeReply { ok: false };
    };
    let notice: PowerNotice = match serde_json::from_slice(payload) {
        Ok(notice) => notice,
        Err(err) => {
            tracing::warn!(%node, %err, "bad power notice");
            return PowerNoticeReply { ok: false };
        }
    };
    let Ok(id) = i64::try_from(notice.instance_id) else {
        return PowerNoticeReply { ok: true };
    };
    match power::follow_node(state, id, node, notice.power, notice.observed_at).await {
        Ok(()) => PowerNoticeReply { ok: true },
        Err(err) => {
            tracing::error!(%node, instance = notice.instance_id, %err, "record power notice");
            PowerNoticeReply { ok: false }
        }
    }
}

/// Corrects a missed notice from the latest node-state report. In-flight Operations keep their locks.
pub async fn reconcile(state: &AppState, observed: &orbit_proto::state::NodeState) {
    use orbit_proto::PowerState;
    if observed.instance_power.is_empty() {
        return;
    }
    let rows = async {
        crate::db::sql("SELECT id, power FROM instances WHERE node = ?1 AND status = 'active' AND kind != 'production'")?
            .bind(&observed.node)
            .select()
            .await
    }.await;
    let rows = match rows {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(node = %observed.node, %error, "read development Instance power");
            return;
        }
    };
    for row in rows {
        let (Ok(id), Ok(stored)) = (row.try_get::<i64>(0), row.try_get::<String>(1)) else {
            continue;
        };
        let Some(&power) = observed.instance_power.get(&id.unsigned_abs()) else {
            continue;
        };
        let desired = match power {
            PowerState::Asleep => crate::db::instances::power::ASLEEP,
            PowerState::Awake => crate::db::instances::power::AWAKE,
        };
        if stored != desired
            && let Err(error) =
                power::follow_node(state, id, &observed.node, power, observed.observed_at).await
        {
            tracing::debug!(node = %observed.node, instance_id = id, %error, "reconcile development Instance power");
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use laravel::Application;
    use orbit_proto::PowerState;

    use super::*;
    use crate::{api::tests::state, db::instances as idb};

    fn notice(id: i64) -> Vec<u8> {
        serde_json::to_vec(&PowerNotice {
            instance_id: id.unsigned_abs(),
            power: PowerState::Awake,
            observed_at: Utc::now(),
        })
        .unwrap()
    }

    #[laravel::test(app = crate::app::testing)]
    async fn only_the_instances_node_records_its_wake(app: Application) {
        let state = state(&app).await;
        let prefix = &state.subject_prefix;
        let i = crate::db::schedules::tests::instance(
            crate::db::instances::tests::project("shop").await,
        )
        .await;
        idb::set_status(i, idb::status::ACTIVE, Utc::now())
            .await
            .unwrap();
        let host = idb::get(i).await.unwrap().unwrap().node;
        idb::set_power(i, idb::power::ASLEEP, Utc::now())
            .await
            .unwrap();

        // Another node's word changes nothing, and is never sent again.
        let other = subject::power(prefix, "elsewhere");
        assert!(answer(&state, &other, &notice(i)).await.ok);
        assert_eq!(
            idb::get(i).await.unwrap().unwrap().power,
            idb::power::ASLEEP
        );

        let own = subject::power(prefix, &host);
        let asleep = serde_json::to_vec(&PowerNotice {
            instance_id: i.unsigned_abs(),
            power: PowerState::Asleep,
            observed_at: Utc::now(),
        })
        .unwrap();
        assert!(answer(&state, &own, &notice(i)).await.ok);
        assert_eq!(idb::get(i).await.unwrap().unwrap().power, idb::power::AWAKE);
        // A sleep notice that was delayed until after the wake cannot send the record backwards.
        assert!(answer(&state, &own, &asleep).await.ok);
        assert_eq!(idb::get(i).await.unwrap().unwrap().power, idb::power::AWAKE);
        // The next wake may arrive before its sleep, while Gateway already records the Instance as awake.
        let delayed = serde_json::to_vec(&PowerNotice {
            instance_id: i.unsigned_abs(),
            power: PowerState::Asleep,
            observed_at: Utc::now(),
        })
        .unwrap();
        assert!(answer(&state, &own, &notice(i)).await.ok);
        assert!(answer(&state, &own, &delayed).await.ok);
        assert_eq!(idb::get(i).await.unwrap().unwrap().power, idb::power::AWAKE);

        assert!(
            answer(&state, &own, &notice(9999)).await.ok,
            "an unknown Instance"
        );
        assert!(
            !answer(&state, &own, b"{").await.ok,
            "unreadable: sent again"
        );
        assert!(
            !answer(&state, "omega.agent.x.schedule_runs", &notice(i))
                .await
                .ok
        );

        // A node-state report repairs a missed idle-sleep notice.
        let report = serde_json::from_value(serde_json::json!({
            "node": host,
            "observed_at": Utc::now(),
            "roles": {},
            "tools": {},
            "settings": "",
            "instance_power": {i.to_string(): "asleep"},
        }))
        .unwrap();
        reconcile(&state, &report).await;
        assert_eq!(
            idb::get(i).await.unwrap().unwrap().power,
            idb::power::ASLEEP
        );
    }
}
