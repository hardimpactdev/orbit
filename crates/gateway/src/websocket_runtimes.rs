//! Reverb runtime report listener (`<prefix>.agent.<node>.websocket_runtime`).
//!
//! Each node with the `websocket` role publishes Reverb's boots and periodic reports on
//! `<prefix>.agent.<node>.websocket_runtime` (`observer/websocket_runtime.rs`). This listener
//! stores each report in `websocket_runtimes` using the Gateway's clock (so node clock skew cannot
//! fake freshness) and triggers `api::websockets::catch_up_once` immediately when a reporting node
//! lags behind the current registry revision.

use chrono::{DateTime, Utc};
use futures::StreamExt;
use orbit_proto::subject;
use serde::Deserialize;

use crate::{
    AppState,
    api::websockets as ws_api,
    db::{self, websockets as wdb},
};

/// Runtime report payload published by the agent on `<prefix>.agent.<node>.websocket_runtime` and
/// optionally returned alongside `websocket.registry_apply` / `websocket.app_rotate`.
#[derive(Debug, Clone, Deserialize)]
pub struct IncomingReport {
    pub boot_id: Option<String>,
    pub epoch: Option<String>,
    pub applied_revision: Option<i64>,
    #[serde(default)]
    pub report_sequence: i64,
    pub state: Option<String>,
    pub error: Option<String>,
    pub app_count: Option<i64>,
    pub reported_at: Option<String>,
}

/// Extracts `<node>` from `<prefix>.agent.<node>.websocket_runtime`.
pub fn parse_subject<'a>(prefix: &str, subj: &'a str) -> Option<&'a str> {
    let rest = subj
        .strip_prefix(prefix)?
        .strip_prefix(".agent.")?
        .strip_suffix(".websocket_runtime")?;
    (!rest.is_empty() && !rest.contains('.')).then_some(rest)
}

/// Stores one Reverb runtime report using the Gateway's clock.
pub async fn record_incoming(
    node: &str,
    incoming: IncomingReport,
    now: DateTime<Utc>,
) -> db::Result<bool> {
    let record = wdb::RuntimeRecord {
        node: node.to_owned(),
        boot_id: incoming.boot_id,
        epoch: incoming.epoch,
        applied_revision: incoming.applied_revision,
        report_sequence: incoming.report_sequence,
        state: incoming.state,
        error: incoming.error,
        app_count: incoming.app_count,
        // Gateway's clock prevents node clock skew from faking freshness. A boot message carries no
        // `reported_at` and keeps `reported_at` unset until Reverb sends its first PUT report.
        reported_at: incoming.reported_at.map(|_| now),
    };
    wdb::record_runtime(&record).await
}

/// Handles one incoming runtime report: records it, and if the node owes the current registry
/// revision, starts a catch-up sync immediately rather than waiting for the 30 s tick.
pub async fn handle_report(
    state: &AppState,
    node: &str,
    incoming: IncomingReport,
    now: DateTime<Utc>,
) -> db::Result<bool> {
    let stored = record_incoming(node, incoming, now).await?;
    if stored && wdb::owing().await?.iter().any(|n| n == node) {
        match ws_api::catch_up_once(state).await {
            Ok(Some(op)) => {
                tracing::info!(
                    id = %op.id,
                    node = %node,
                    nodes = %op.input["nodes"],
                    "websocket node reported an older revision; catching up"
                );
            }
            Ok(None) => {}
            Err(err) => tracing::error!(%err, node = %node, "websocket runtime catch-up"),
        }
    }
    Ok(stored)
}

/// Subscribes to `<prefix>.agent.*.websocket_runtime` and records Reverb runtime reports.
pub async fn run(state: AppState) -> anyhow::Result<()> {
    let mut sub = state
        .nats
        .subscribe(subject::websocket_runtime_all(&state.subject_prefix))
        .await?;
    while let Some(msg) = sub.next().await {
        let Some(node) = parse_subject(&state.subject_prefix, msg.subject.as_str()) else {
            tracing::warn!(subject = %msg.subject, "unexpected websocket runtime subject");
            continue;
        };
        let incoming: IncomingReport = match serde_json::from_slice(&msg.payload) {
            Ok(r) => r,
            Err(err) => {
                tracing::warn!(subject = %msg.subject, %err, "bad websocket runtime report");
                continue;
            }
        };
        if let Err(err) = handle_report(&state, node, incoming, Utc::now()).await {
            tracing::error!(%err, node = %node, "store websocket runtime report");
        }
    }
    anyhow::bail!("websocket runtime subscription ended")
}

#[cfg(test)]
mod tests {
    use laravel::Application;
    use orbit_proto::action;
    use serde_json::json;

    use super::*;
    use crate::api::tests::{finished, state};
    use crate::bus::fake::Agent;

    #[test]
    fn subject_parsing_extracts_the_node_strictly() {
        assert_eq!(
            parse_subject("orbit", "orbit.agent.ws1.websocket_runtime"),
            Some("ws1")
        );
        assert_eq!(
            parse_subject("omega", "omega.agent.app-dev.websocket_runtime"),
            Some("app-dev")
        );
        assert_eq!(
            parse_subject("orbit", "other.agent.ws1.websocket_runtime"),
            None
        );
        assert_eq!(
            parse_subject("orbit", "orbit.agent.a.b.websocket_runtime"),
            None
        );
        assert_eq!(
            parse_subject("orbit", "orbit.agent..websocket_runtime"),
            None
        );
    }

    fn serving_app() -> Application {
        crate::app::testing_with(|s| {
            let agent = Agent::new(|kind, params| {
                assert_eq!(kind, action::WEBSOCKET_REGISTRY_APPLY);
                Ok(json!({
                    "epoch": params["snapshot"]["epoch"],
                    "revision": params["snapshot"]["revision"],
                    "confirmed": true,
                    "listener": {"bridge_address": "10.253.0.1", "certificate": "PEM"},
                    "runtime": {
                        "boot_id": "00000000-0000-4000-8000-000000000002",
                        "epoch": params["snapshot"]["epoch"],
                        "applied_revision": params["snapshot"]["revision"],
                        "report_sequence": 5,
                        "state": "serving",
                        "reported_at": Utc::now().to_rfc3339(),
                    }
                }))
            });
            s.bus = std::sync::Arc::new(
                crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
            );
        })
    }

    #[laravel::test(app = serving_app)]
    async fn a_lagging_runtime_report_triggers_catch_up_immediately(app: Application) {
        let s = state(&app).await;
        let now = Utc::now();
        db::insert_node("ws2", "10.0.0.8", &[], now).await.unwrap();
        db::set_role("ws2", "websocket", "active", now)
            .await
            .unwrap();
        let agent = s.bus.agent().unwrap();
        db::record_seal_key("ws2", &agent.seal_key("ws2"))
            .await
            .unwrap();
        db::record_heartbeat("ws2", "0.1.0", now).await.unwrap();
        let v = wdb::create("chat", "cid", "ckey", "csec", now)
            .await
            .unwrap()
            .unwrap();

        let stored = handle_report(
            &s,
            "ws2",
            IncomingReport {
                boot_id: Some("00000000-0000-4000-8000-000000000002".into()),
                epoch: Some(v.epoch.clone()),
                applied_revision: Some(1),
                report_sequence: 1,
                state: Some("serving".into()),
                error: None,
                app_count: Some(0),
                reported_at: Some(now.to_rfc3339()),
            },
            now,
        )
        .await
        .unwrap();
        assert!(stored);
        let ops = db::list_operations(
            &db::OperationFilter {
                node: None,
                kind: Some(ws_api::kind::SYNC),
                status: None,
                before: None,
            },
            10,
        )
        .await
        .unwrap();
        assert_eq!(ops.len(), 1, "catch-up sync started immediately");
        let done = finished(&s, &ops[0].1.id.to_string()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert!(wdb::owing().await.unwrap().is_empty());
        let rt = wdb::runtime_for("ws2").await.unwrap().unwrap();
        assert_eq!(rt.applied_revision, Some(v.revision));
    }
}
