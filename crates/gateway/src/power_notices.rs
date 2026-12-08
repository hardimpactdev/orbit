//! Records each power change a node reports on `<prefix>.agent.<node>.power`: its agent woke a sleeping development
//! Instance on a visit to its `wake.sock`. The Gateway is not in that visit's path; it only follows with its record.
//!
//! Only the Instance's own node may report it. A notice that arrives while an Operation holds the Instance is still
//! recorded: the node's word is what the container is. A notice is safe to repeat.

use chrono::Utc;
use futures::StreamExt;
use orbit_proto::{PowerNotice, PowerNoticeReply, PowerState, subject};

use crate::{AppState, db::instances as idb};

pub async fn run(state: AppState) -> anyhow::Result<()> {
    let prefix = state.subject_prefix.clone();
    let mut sub = state.nats.subscribe(subject::power_all(&prefix)).await?;
    while let Some(msg) = sub.next().await {
        let Some(reply) = msg.reply.clone() else {
            continue;
        };
        let answer = answer(&prefix, &msg.subject, &msg.payload).await;
        let payload = serde_json::to_vec(&answer)?;
        if let Err(err) = state.nats.publish(reply, payload.into()).await {
            tracing::warn!(%err, "answer a power notice");
        }
    }
    anyhow::bail!("power notice subscription ended")
}

/// The answer to one notice: `ok` once the record follows, or when it never can (an unknown Instance, another node's
/// Instance). A notice that does not parse or a database failure answers `ok: false`, so the node sends it again.
pub async fn answer(prefix: &str, subject: &str, payload: &[u8]) -> PowerNoticeReply {
    let Some(node) = subject::power_node(prefix, subject) else {
        return PowerNoticeReply { ok: false };
    };
    let notice: PowerNotice = match serde_json::from_slice(payload) {
        Ok(notice) => notice,
        Err(err) => {
            tracing::warn!(%node, %err, "bad power notice");
            return PowerNoticeReply { ok: false };
        }
    };
    match record(node, &notice).await {
        Ok(()) => PowerNoticeReply { ok: true },
        Err(err) => {
            tracing::error!(%node, instance = notice.instance_id, %err, "record power notice");
            PowerNoticeReply { ok: false }
        }
    }
}

async fn record(node: &str, notice: &PowerNotice) -> laravel::Result<()> {
    let Ok(id) = i64::try_from(notice.instance_id) else {
        return Ok(());
    };
    let Some(i) = idb::get(id).await? else {
        tracing::debug!(%node, instance = id, "power notice of an unknown Instance dropped");
        return Ok(());
    };
    if i.node != node {
        tracing::warn!(%node, instance = id, "a node that does not host the Instance reported its power");
        return Ok(());
    }
    let power = match notice.power {
        PowerState::Awake => idb::power::AWAKE,
        PowerState::Asleep => idb::power::ASLEEP,
    };
    if i.power != power {
        idb::set_power(id, power, Utc::now()).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use laravel::Application;

    use super::*;

    const PREFIX: &str = "omega";

    fn notice(id: i64) -> Vec<u8> {
        serde_json::to_vec(&PowerNotice {
            instance_id: id.unsigned_abs(),
            power: PowerState::Awake,
        })
        .unwrap()
    }

    #[laravel::test(app = crate::app::testing)]
    async fn only_the_instances_node_records_its_wake(_app: Application) {
        let i = crate::db::schedules::tests::instance(
            crate::db::instances::tests::project("shop").await,
        )
        .await;
        let host = idb::get(i).await.unwrap().unwrap().node;
        idb::set_power(i, idb::power::ASLEEP, Utc::now())
            .await
            .unwrap();

        // Another node's word changes nothing, and is never sent again.
        let other = subject::power(PREFIX, "elsewhere");
        assert!(answer(PREFIX, &other, &notice(i)).await.ok);
        assert_eq!(
            idb::get(i).await.unwrap().unwrap().power,
            idb::power::ASLEEP
        );

        let own = subject::power(PREFIX, &host);
        assert!(answer(PREFIX, &own, &notice(i)).await.ok);
        assert_eq!(idb::get(i).await.unwrap().unwrap().power, idb::power::AWAKE);
        // A repeat is fine.
        assert!(answer(PREFIX, &own, &notice(i)).await.ok);

        assert!(
            answer(PREFIX, &own, &notice(9999)).await.ok,
            "an unknown Instance"
        );
        assert!(
            !answer(PREFIX, &own, b"{").await.ok,
            "unreadable: sent again"
        );
        assert!(
            !answer(PREFIX, "omega.agent.x.schedule_runs", &notice(i))
                .await
                .ok
        );
    }
}
