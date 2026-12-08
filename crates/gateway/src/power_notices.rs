//! Records each power change a node reports on `<prefix>.agent.<node>.power`: its agent woke a sleeping development
//! Instance on a visit to its `wake.sock`. The Gateway is not in that visit's path; it only follows with its record.
//!
//! Only the Instance's own node may report it. A notice is safe to repeat and records a wake after Conn revocation.

use futures::StreamExt as _;
use orbit_proto::{PowerNotice, PowerNoticeReply, subject};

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
            let answer = answer(state, &msg.subject, &msg.payload).await;
            match serde_json::to_vec(&answer) {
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
    match power::follow_node(state, id, node, notice.power).await {
        Ok(()) => PowerNoticeReply { ok: true },
        Err(err) => {
            tracing::error!(%node, instance = notice.instance_id, %err, "record power notice");
            PowerNoticeReply { ok: false }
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
        assert!(answer(&state, &own, &notice(i)).await.ok);
        assert_eq!(idb::get(i).await.unwrap().unwrap().power, idb::power::AWAKE);
        // A repeat is fine.
        assert!(answer(&state, &own, &notice(i)).await.ok);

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
    }
}
