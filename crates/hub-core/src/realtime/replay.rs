//! An ordered JetStream pull consumer per replay grant. The Gateway checks each pull's
//! reply address before JetStream delivers to it.

use std::time::Duration;

use async_nats::jetstream::{
    self,
    consumer::{AckPolicy, DeliverPolicy, pull},
    stream::Config,
};
use futures::StreamExt as _;
use orbit_proto::{stream, subject};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    AppState,
    api::{ApiError, ApiResult},
};

const EVENT_AGE: Duration = Duration::from_secs(3600);
const CONSUMER_IDLE: Duration = Duration::from_secs(16 * 60);
const MAX_BATCH: u16 = 64;
const PULL_EXPIRY: Duration = Duration::from_secs(5);

#[derive(Debug, Serialize)]
pub struct Replay {
    stream: String,
    subject: String,
    inbox_prefix: String,
    after: u64,
}

fn pull_root(prefix: &str) -> String {
    format!("{prefix}.replay")
}

pub fn pull_subject(prefix: &str, id: Uuid) -> String {
    format!("{}.{id}", pull_root(prefix))
}

pub fn consumer_name(id: Uuid) -> String {
    format!("realtime-{id}")
}

pub async fn start(state: &AppState) -> anyhow::Result<async_nats::Subscriber> {
    let prefix = &state.subject_prefix;
    jetstream::new(state.nats.clone())
        .get_or_create_stream(Config {
            name: stream::events(prefix),
            subjects: vec![subject::events_all(prefix), subject::profiles_all(prefix)],
            max_age: EVENT_AGE,
            max_bytes: 256 * 1024 * 1024,
            ..Default::default()
        })
        .await
        .map_err(anyhow::Error::msg)?;
    let requests = state
        .nats
        .subscribe(format!("{}.*", pull_root(prefix)))
        .await?;
    state.nats.flush().await?;
    Ok(requests)
}

pub async fn provision(
    state: &AppState,
    profile: i64,
    id: Uuid,
    after: Option<u64>,
) -> ApiResult<Replay> {
    fn unavailable(error: impl std::fmt::Display) -> ApiError {
        tracing::warn!(%error, "provision event replay");
        replay_unavailable()
    }

    let prefix = &state.subject_prefix;
    let stream_name = stream::events(prefix);
    let events = jetstream::new(state.nats.clone())
        .get_stream(&stream_name)
        .await
        .map_err(unavailable)?;
    let retained = &events.cached_info().state;
    let after = after.unwrap_or(retained.last_sequence);
    if after > retained.last_sequence || after.saturating_add(1) < retained.first_sequence {
        return Err(cursor_unavailable());
    }
    events
        .create_consumer(pull::Config {
            name: Some(consumer_name(id)),
            filter_subjects: vec![
                subject::events_all(prefix),
                subject::profile_events(prefix, profile, ">"),
            ],
            deliver_policy: DeliverPolicy::ByStartSequence {
                start_sequence: after.saturating_add(1),
            },
            // The client resumes from its last applied stream sequence with a new grant.
            ack_policy: AckPolicy::None,
            inactive_threshold: CONSUMER_IDLE,
            memory_storage: true,
            max_waiting: 1,
            max_batch: i64::from(MAX_BATCH),
            max_expires: PULL_EXPIRY,
            ..Default::default()
        })
        .await
        .map_err(unavailable)?;
    Ok(grant(prefix, id, after))
}

/// The replay half of a grant for consumer `id`, delivering from `after + 1`.
fn grant(prefix: &str, id: Uuid, after: u64) -> Replay {
    Replay {
        stream: stream::events(prefix),
        subject: pull_subject(prefix, id),
        inbox_prefix: subject::inbox(&consumer_name(id)),
        after,
    }
}

fn cursor_unavailable() -> ApiError {
    ApiError::conflict(
        "realtime.cursor_unavailable",
        "The replay cursor is outside the retained stream. Refresh current state and request a new cursor.",
    )
}

fn replay_unavailable() -> ApiError {
    ApiError::new(
        axum::http::StatusCode::SERVICE_UNAVAILABLE,
        "realtime.replay_unavailable",
        "The realtime events stream is unavailable.",
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pull {
    batch: u16,
}

pub async fn serve(state: AppState, mut requests: async_nats::Subscriber) {
    let prefix = &state.subject_prefix;
    let root = format!("{}.", pull_root(prefix));
    let stream = stream::events(prefix);
    while let Some(message) = requests.next().await {
        let Some(id) = message
            .subject
            .strip_prefix(&root)
            .and_then(|id| id.parse::<Uuid>().ok())
        else {
            continue;
        };
        let Some(reply) = message.reply else { continue };
        // JetStream sends pulled events to the caller's reply address. Constrain that address
        // before forwarding, since a raw JetStream pull can name another client's subject.
        if !subject::own_inbox(&consumer_name(id), &reply) {
            continue;
        }
        let Ok(Pull {
            batch: batch @ 1..=MAX_BATCH,
        }) = serde_json::from_slice(&message.payload)
        else {
            continue;
        };
        let next = format!("$JS.API.CONSUMER.MSG.NEXT.{stream}.{}", consumer_name(id));
        let body = serde_json::json!({ "batch": batch, "expires": PULL_EXPIRY.as_nanos() });
        if let Err(error) = state
            .nats
            .publish_with_reply(next, reply, body.to_string().into())
            .await
        {
            tracing::warn!(%error, "forward event pull");
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    /// `contracts/realtime-auth.json` holds the replay grant and refusals Conn's clients decode. They are exactly what
    /// `provision` answers for the default subject prefix.
    #[test]
    fn replay_answers_match_the_shared_contract_fixture() {
        let fixture: Value =
            serde_json::from_str(include_str!("../../../../contracts/realtime-auth.json")).unwrap();
        let id: Uuid = "9d6b1e5c-4a3f-4a1b-9f0e-6d2c3f5a7b81".parse().unwrap();
        assert_eq!(
            json!(grant(orbit_proto::DEFAULT_SUBJECT_PREFIX, id, 41)),
            fixture["replay_grant"]["answer"]["data"]["replay"],
            "replay grant"
        );
        for (name, error) in [
            ("cursor_unavailable", cursor_unavailable()),
            ("replay_unavailable", replay_unavailable()),
        ] {
            assert_eq!(
                u64::from(error.status().as_u16()),
                fixture[name]["status"].as_u64().unwrap(),
                "{name}"
            );
            assert_eq!(error.body(), fixture[name]["answer"], "{name}");
        }
    }
}
