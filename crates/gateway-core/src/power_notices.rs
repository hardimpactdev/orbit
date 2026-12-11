//! Records local idle sleeps and wakes a node reports on `<prefix>.agent.<node>.power`. The Gateway
//! follows with its record and also reconciles from the node-state watch if a notice was lost.
//!
//! Only the Instance's own node may report it. A notice is safe to repeat and records a wake after Conn revocation.

use orbit_proto::{IdleSleepReply, IdleSleepRequest, PowerNotice, PowerNoticeReply, subject};

use crate::{
    AppState,
    node_requests::{NodeRequest, NodeRequests},
    operations::{conn, power},
};

pub async fn run(state: AppState) -> anyhow::Result<()> {
    let requests = subscribe(&state).await?;
    serve(state, requests).await
}

/// Subscribes to every node's power notices. The Gateway subscribes during boot and serves after Operation recovery.
pub async fn subscribe(state: &AppState) -> anyhow::Result<NodeRequests> {
    NodeRequests::subscribe(&state.nats, subject::power_all(&state.subject_prefix)).await
}

/// Answers power notices on `requests` until the subscription ends.
pub async fn serve(state: AppState, requests: NodeRequests) -> anyhow::Result<()> {
    // The listener is served after Operation recovery marks interrupted holds revoking.
    let startup = state.clone();
    laravel::task::spawn(async move {
        if let Err(err) = conn::retry_revocations_after_restart(&startup).await {
            tracing::error!(%err, "load pending Conn revocations after restart");
        }
    });
    receive(&state, requests).await;
    anyhow::bail!("power notice subscription ended")
}

async fn receive(
    state: &AppState,
    mut requests: NodeRequests<impl futures::Stream<Item = async_nats::Message> + Unpin>,
) {
    requests.serve(32, |request| handle(state, request)).await;
}

async fn handle(state: &AppState, request: NodeRequest) -> anyhow::Result<()> {
    if let Ok(query) = serde_json::from_slice::<IdleSleepRequest>(&request.payload) {
        request
            .reply
            .json(&idle_eligibility(&request.node, query).await)
            .await
    } else {
        request
            .reply
            .json(&answer(state, &request.node, &request.payload).await)
            .await
    }
}

pub async fn idle_eligibility(node: &str, request: IdleSleepRequest) -> IdleSleepReply {
    use crate::{db, operations::instances};
    let eligible = async {
        let Ok(id) = i64::try_from(request.idle_instance_id) else {
            return Ok(false);
        };
        if instances::busy(id, &instances::busy_kinds()).await {
            return Ok(false);
        }
        db::instances::allows_idle_sleep(id, node).await
    }
    .await;
    IdleSleepReply {
        eligible: eligible.unwrap_or_else(|err| {
            tracing::warn!(instance_id = request.idle_instance_id, %err, "read idle sleep policy");
            false
        }),
    }
}

/// The answer to one notice: `ok` once the record follows, or when it never can (an unknown Instance, another node's
/// Instance). A parse, revoke or database failure answers `ok: false`, so the node sends it again.
pub async fn answer(state: &AppState, node: &str, payload: &[u8]) -> PowerNoticeReply {
    let notice = match serde_json::from_slice::<PowerNotice>(payload) {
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
        crate::db::sql("SELECT id, power FROM instances WHERE node = ?1 AND status = 'active'")?
            .bind(&observed.node)
            .select()
            .await
    }
    .await;
    let rows = match rows {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(node = %observed.node, %error, "read Instance power");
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
            tracing::debug!(node = %observed.node, instance_id = id, %error, "reconcile Instance power");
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

    #[laravel::test(app = crate::testing::testing)]
    async fn a_power_notice_with_a_foreign_inbox_cannot_wake_the_instance(app: Application) {
        let state = state(&app).await;
        let id = crate::db::schedules::tests::instance(idb::tests::project("shop").await).await;
        idb::set_status(id, idb::status::ACTIVE, Utc::now())
            .await
            .unwrap();
        idb::set_power(id, idb::power::ASLEEP, Utc::now())
            .await
            .unwrap();
        let host = idb::get(id).await.unwrap().unwrap().node;
        let message = crate::node_requests::test_message(
            subject::power(&state.subject_prefix, &host),
            Some("_INBOX.other.abc"),
            notice(id),
        );
        let requests = NodeRequests::fixture(
            &state.nats,
            subject::power_all(&state.subject_prefix),
            [message],
        );
        receive(&state, requests).await;
        assert_eq!(
            idb::get(id).await.unwrap().unwrap().power,
            idb::power::ASLEEP
        );
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn only_the_instances_node_records_its_wake(app: Application) {
        let state = state(&app).await;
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
        assert!(answer(&state, "elsewhere", &notice(i)).await.ok);
        assert_eq!(
            idb::get(i).await.unwrap().unwrap().power,
            idb::power::ASLEEP
        );

        let asleep = serde_json::to_vec(&PowerNotice {
            instance_id: i.unsigned_abs(),
            power: PowerState::Asleep,
            observed_at: Utc::now(),
        })
        .unwrap();
        assert!(answer(&state, &host, &notice(i)).await.ok);
        assert_eq!(idb::get(i).await.unwrap().unwrap().power, idb::power::AWAKE);
        // A sleep notice that was delayed until after the wake cannot send the record backwards.
        assert!(answer(&state, &host, &asleep).await.ok);
        assert_eq!(idb::get(i).await.unwrap().unwrap().power, idb::power::AWAKE);
        // The next wake may arrive before its sleep, while Gateway already records the Instance as awake.
        let delayed = serde_json::to_vec(&PowerNotice {
            instance_id: i.unsigned_abs(),
            power: PowerState::Asleep,
            observed_at: Utc::now(),
        })
        .unwrap();
        assert!(answer(&state, &host, &notice(i)).await.ok);
        assert!(answer(&state, &host, &delayed).await.ok);
        assert_eq!(idb::get(i).await.unwrap().unwrap().power, idb::power::AWAKE);

        assert!(
            answer(&state, &host, &notice(9999)).await.ok,
            "an unknown Instance"
        );
        assert!(
            !answer(&state, &host, b"{").await.ok,
            "unreadable: sent again"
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
