//! Record events for open clients, Orbit's realtime model on NATS. Triggers write one `record_events` row in the same
//! transaction as each change to a node, Instance, Route, Process, Operation or Activity (see the migration
//! `activities_and_record_events`); this loop sends the committed rows in order on `<prefix>.events.<type>` and
//! deletes them. A client subscribes once to `<prefix>.events.>`, authenticated by the API's bearer token through the
//! NATS auth callout ([`crate::nats_auth`]).
//!
//! Each event is Orbit's envelope `{type, id, at, data}`. `data` is the record as the API's show (or list) answers
//! it, read when the event is sent, so it never holds more than the API shows: no secret, no `.env` value. A
//! `*.deleted` event carries a short identifying snapshot.
//!
//! Ported from the old Rust Gateway's `broadcast_stage.rs` (the outbox triggers) and `record_broadcast.rs` (the
//! drain and its `orbit.events.<type>` NATS publish). Left out: the Reverb publisher and its destinations, and the
//! EVENTS JetStream replay; a client reads the lists again after it reconnects.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use chrono::Utc;
use serde_json::{Value, json};

use crate::{AppState, api, db, heartbeats::Liveness};

/// Every event type a client can receive.
pub const EVENT_TYPES: &[&str] = &[
    "node.created",
    "node.updated",
    "node.deleted",
    "instance.created",
    "instance.updated",
    "instance.deleted",
    "route.created",
    "route.updated",
    "route.deleted",
    "process.created",
    "process.updated",
    "process.deleted",
    "operation.created",
    "operation.updated",
    "activity.created",
];

/// Rows sent per pass.
const BATCH: i64 = 100;

/// How often the loop looks for new rows, and how often it checks node liveness.
const TICK: Duration = Duration::from_millis(250);
const LIVENESS_EVERY: u32 = 4;

/// A row nobody could send within this time is dropped: events are live notices, not a log.
const STALE_SECS: i64 = 3600;

struct Row {
    id: i64,
    kind: String,
    record_id: String,
    snapshot: Option<String>,
    at: String,
}

/// The envelope's `id`: a number for numbered records, else the text (a node name, an Operation UUID).
fn envelope_id(record_id: &str) -> Value {
    record_id
        .parse::<i64>()
        .map_or_else(|_| json!(record_id), |n| json!(n))
}

/// The record as the API shows it now, or None when it is gone (a later `*.deleted` event follows).
async fn record(state: &AppState, kind: &str, id: &str) -> db::Result<Option<Value>> {
    let family = kind.split('.').next().unwrap_or_default();
    let found = match family {
        "node" => api::nodes::record(state, id).await,
        "instance" => api::instances::record(id).await,
        "route" => api::routes::record(id).await,
        "process" => api::processes::record(id).await,
        "operation" => api::operations::record(id).await,
        "activity" => {
            let Ok(n) = id.parse::<i64>() else {
                return Ok(None);
            };
            return Ok(db::activities::get(n).await?.map(|a| a.row()));
        }
        _ => return Ok(None),
    };
    match found {
        Ok(v) => Ok(Some(v)),
        Err(err) if err.is_not_found() => Ok(None),
        Err(_) => Err(laravel::Error::msg(format!("read {family} {id}"))),
    }
}

async fn claim() -> db::Result<Vec<Row>> {
    let cutoff = (Utc::now() - chrono::TimeDelta::seconds(STALE_SECS))
        .format("%Y-%m-%dT%H:%M:%S")
        .to_string();
    let dropped = db::sql("DELETE FROM record_events WHERE created_at < ?1")?
        .bind(cutoff)
        .delete()
        .await?;
    if dropped > 0 {
        tracing::warn!(dropped, "dropped record events older than an hour");
    }
    let rows = db::sql(
        "SELECT id, type, record_id, snapshot, created_at FROM record_events ORDER BY id LIMIT ?1",
    )?
    .bind(BATCH)
    .select()
    .await?;
    rows.iter()
        .map(|r| {
            Ok(Row {
                id: r.try_get(0)?,
                kind: r.try_get(1)?,
                record_id: r.try_get(2)?,
                snapshot: r.try_get(3)?,
                at: r.try_get(4)?,
            })
        })
        .collect()
}

/// One envelope, or None when there is nothing to send for the row.
async fn envelope(state: &AppState, row: &Row) -> db::Result<Option<Value>> {
    let data = if row.kind.ends_with(".deleted") {
        row.snapshot
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
    } else {
        record(state, &row.kind, &row.record_id).await?
    };
    Ok(data.map(|mut data| {
        redact_strings(&mut data);
        json!({"type": row.kind, "id": envelope_id(&row.record_id), "at": row.at, "data": data})
    }))
}

/// Runs every string through the shared secret redaction, so an Operation's error or result never reaches a client
/// with a secret in it, whatever wrote it.
fn redact_strings(value: &mut Value) {
    match value {
        Value::String(s) => *s = orbit_redact::redact_text(s),
        Value::Array(items) => items.iter_mut().for_each(redact_strings),
        Value::Object(map) => map.values_mut().for_each(redact_strings),
        _ => {}
    }
}

/// Sends the committed rows in order through `publish` (subject, payload; false when it failed) and deletes what it
/// sent. A change written several times since the last pass goes out once, with the record as it is now. Returns how
/// many events went out.
pub async fn drain<F, Fut>(state: &AppState, mut publish: F) -> db::Result<usize>
where
    F: FnMut(String, Vec<u8>) -> Fut,
    Fut: Future<Output = bool>,
{
    let rows = claim().await?;
    let Some(last) = rows.last().map(|r| r.id) else {
        return Ok(0);
    };
    let mut seen = HashSet::new();
    let mut sent = 0;
    for row in &rows {
        if !row.kind.ends_with(".deleted")
            && !seen.insert((row.kind.clone(), row.record_id.clone()))
        {
            continue;
        }
        let Some(event) = envelope(state, row).await? else {
            continue;
        };
        let subject = orbit_proto::subject::events(&state.subject_prefix, &row.kind);
        if !publish(subject, event.to_string().into_bytes()).await {
            // Keep the rest; the next pass sends them again, in order.
            db::sql("DELETE FROM record_events WHERE id < ?1")?
                .bind(row.id)
                .delete()
                .await?;
            return Ok(sent);
        }
        sent += 1;
    }
    db::sql("DELETE FROM record_events WHERE id <= ?1")?
        .bind(last)
        .delete()
        .await?;
    Ok(sent)
}

/// Queues `node.updated` for each node that went online or offline since the last check. A heartbeat alone sends
/// nothing, so this is how a client learns a node's liveness changed.
///
/// While a node's liveness is [`Liveness::Unknown`] (the heartbeat subscriber is stalled, disconnected, or still
/// settling), it is left at its previous known state so a stalled subscriber never flaps every node offline.
pub async fn check_liveness(
    state: &AppState,
    online: &mut HashMap<String, bool>,
) -> db::Result<()> {
    let now = Utc::now();
    let mut current = HashMap::new();
    for r in db::sql("SELECT name, last_seen FROM nodes")?
        .select()
        .await?
    {
        let name: String = r.try_get(0)?;
        match state.agents.liveness(db::opt_time(&r, 1)?, now) {
            Liveness::Unknown => {
                if let Some(&was) = online.get(&name) {
                    current.insert(name, was);
                }
            }
            Liveness::Online => {
                current.insert(name, true);
            }
            Liveness::Offline { .. } | Liveness::NotSeen => {
                current.insert(name, false);
            }
        }
    }
    for (name, is) in &current {
        if online.get(name).is_some_and(|was| was != is) {
            db::sql("INSERT INTO record_events (type, record_id) VALUES ('node.updated', ?1)")?
                .bind(name)
                .insert()
                .await?;
        }
    }
    *online = current;
    Ok(())
}

/// Sends record events until the Gateway stops. A failed pass is logged and tried again.
pub async fn run(state: AppState) {
    let mut online = HashMap::new();
    let mut ticks = 0u32;
    loop {
        if ticks.is_multiple_of(LIVENESS_EVERY)
            && let Err(err) = check_liveness(&state, &mut online).await
        {
            tracing::error!(%err, "check node liveness for record events");
        }
        ticks = ticks.wrapping_add(1);
        let nats = state.nats.clone();
        let publish = |subject: String, payload: Vec<u8>| {
            let nats = nats.clone();
            async move { nats.publish(subject, payload.into()).await.is_ok() }
        };
        match drain(&state, publish).await {
            Ok(0) => {}
            Ok(_) => {
                if let Err(err) = tokio::time::timeout(Duration::from_secs(2), state.nats.flush())
                    .await
                    .map_err(|_| "timed out".to_owned())
                    .and_then(|r| r.map_err(|e| e.to_string()))
                {
                    tracing::warn!(%err, "flush record events");
                }
            }
            Err(err) => tracing::error!(%err, "send record events"),
        }
        tokio::time::sleep(TICK).await;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::http::{Method, StatusCode};
    use laravel::Application;
    use serde_json::json;

    use super::*;
    use crate::api::tests::{call, finished, state};

    /// A subscribed client: every event published on `<prefix>.events.>`.
    #[derive(Clone, Default)]
    struct Client(Arc<Mutex<Vec<(String, Value)>>>);

    impl Client {
        fn publish(&self) -> impl FnMut(String, Vec<u8>) -> std::future::Ready<bool> + '_ {
            |subject, payload| {
                if subject.starts_with("orbit.events.") {
                    let event: Value = serde_json::from_slice(&payload).unwrap();
                    self.0.lock().unwrap().push((subject, event));
                }
                std::future::ready(true)
            }
        }

        fn types(&self) -> HashSet<String> {
            self.0
                .lock()
                .unwrap()
                .iter()
                .map(|(_, e)| e["type"].as_str().unwrap().to_owned())
                .collect()
        }

        fn all(&self) -> Vec<(String, Value)> {
            self.0.lock().unwrap().clone()
        }
    }

    /// An offline app-dev node and a Laravel Project, as the Instance tests set them up.
    async fn fleet(s: &crate::api::tests::TestState) {
        db::insert_node("dev", "10.0.0.5", &["app-dev".into()], Utc::now())
            .await
            .unwrap();
        db::set_role("dev", "app-dev", "active", Utc::now())
            .await
            .unwrap();
        let (status, body) = call(
            s,
            Method::POST,
            "/api/v1/projects",
            Some(json!({"slug": "shop", "type": "laravel-app",
                "repository_url": "https://github.com/acme/shop.git", "root": "public", "default_branch": "main"})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }

    /// Operations that change each record kind: instance:create (an Instance and its Route), node:role:add and
    /// process:create, each run to its end (the node is offline, so each fails there).
    async fn operate(s: &crate::api::tests::TestState) {
        let starts = [
            (
                "/api/v1/instances",
                json!({"project": "shop", "node": "dev", "name": "default", "domain": "shop.orbit"}),
            ),
            ("/api/v1/nodes/dev/roles", json!({"role": "database"})),
            (
                "/api/v1/processes",
                json!({"target_type": "node", "target_id": "dev", "name": "web",
                "runtime": "systemd", "command": ["/usr/bin/sleep", "infinity"],
                "environment": {"API_KEY": "hunter2hunter2"}, "start": true}),
            ),
        ];
        for (path, body) in starts {
            let (status, op) = call(s, Method::POST, path, Some(body)).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{path}: {op}");
            finished(s, op["data"]["id"].as_str().unwrap()).await;
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_subscribed_client_receives_each_record_kind_an_operation_changes(app: Application) {
        let s = state(&app).await;
        fleet(&s).await;
        // Nothing queued so far goes to this client.
        drain(&s, |_, _| std::future::ready(true)).await.unwrap();

        operate(&s).await;
        let client = Client::default();
        while drain(&s, client.publish()).await.unwrap() > 0 {}

        let types = client.types();
        for kind in [
            "instance.created",
            "instance.updated",
            "route.created",
            "node.updated",
            "process.created",
            "process.updated",
            "operation.created",
            "operation.updated",
            "activity.created",
        ] {
            assert!(types.contains(kind), "no {kind} in {types:?}");
        }
        for (subject, event) in client.all() {
            assert_eq!(
                subject,
                format!("orbit.events.{}", event["type"].as_str().unwrap())
            );
            assert!(
                event["at"].is_string() && event["data"].is_object(),
                "{event}"
            );
            assert!(
                !event.to_string().contains("hunter2"),
                "a secret was pushed: {event}"
            );
        }
        // The data is the record as the API shows it.
        let process = client
            .all()
            .into_iter()
            .rev()
            .find(|(_, e)| e["type"] == "process.updated")
            .unwrap()
            .1;
        assert_eq!(process["data"]["status"], "failed");
        assert_eq!(
            process["data"]["runtime_config"]["environment"]["API_KEY"],
            "[REDACTED]"
        );
        let node = client
            .all()
            .into_iter()
            .find(|(_, e)| e["type"] == "node.updated")
            .unwrap()
            .1;
        assert_eq!(node["id"], "dev");
        assert_eq!(node["data"]["name"], "dev");

        // Every row went out once: a second pass sends nothing.
        let again = Client::default();
        assert_eq!(drain(&s, again.publish()).await.unwrap(), 0);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_failed_publish_keeps_the_rest_in_order_and_deletes_send_a_snapshot(
        app: Application,
    ) {
        let s = state(&app).await;
        fleet(&s).await;
        drain(&s, |_, _| std::future::ready(true)).await.unwrap();
        db::sql("UPDATE nodes SET host = '10.0.0.6' WHERE name = 'dev'")
            .unwrap()
            .update()
            .await
            .unwrap();
        db::sql("DELETE FROM nodes WHERE name = 'dev'")
            .unwrap()
            .delete()
            .await
            .unwrap();

        // The first publish fails: nothing is lost.
        let mut first = true;
        let sent = drain(&s, |_, _| std::future::ready(!std::mem::take(&mut first)))
            .await
            .unwrap();
        assert_eq!(sent, 0);
        let client = Client::default();
        drain(&s, client.publish()).await.unwrap();
        let events = client.all();
        // The update's node is gone by now, so only the deletion (and the Activity) go out.
        let deleted = events
            .iter()
            .find(|(_, e)| e["type"] == "node.deleted")
            .unwrap();
        assert_eq!(deleted.1["data"], json!({"name": "dev"}));
        assert!(events.iter().all(|(_, e)| e["type"] != "node.updated"));
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_node_going_offline_or_online_sends_node_updated(app: Application) {
        let s = state(&app).await;
        db::insert_node("n1", "h", &[], Utc::now()).await.unwrap();
        db::test_heartbeat("n1", Utc::now()).await.unwrap();
        let mut online = HashMap::new();
        check_liveness(&s, &mut online).await.unwrap();
        drain(&s, |_, _| std::future::ready(true)).await.unwrap();

        // A heartbeat alone sends nothing.
        db::test_heartbeat("n1", Utc::now()).await.unwrap();
        check_liveness(&s, &mut online).await.unwrap();
        let client = Client::default();
        drain(&s, client.publish()).await.unwrap();
        assert!(client.all().is_empty(), "{:?}", client.all());

        db::test_heartbeat("n1", Utc::now() - chrono::TimeDelta::hours(1))
            .await
            .unwrap();
        check_liveness(&s, &mut online).await.unwrap();
        drain(&s, client.publish()).await.unwrap();
        let events = client.all();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].1["type"], "node.updated");
        assert_eq!(events[0].1["data"]["online"], false);
        assert_eq!(events[0].1["data"]["health"], "offline");
        assert_eq!(events[0].1["data"]["agent"]["state"], "offline");
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_stalled_subscriber_does_not_flap_nodes_offline_in_realtime_events(app: Application) {
        let s = state(&app).await;
        let now = Utc::now();
        db::insert_node("n1", "h", &[], now).await.unwrap();
        db::insert_node("n2", "h2", &[], now).await.unwrap();
        db::test_heartbeat("n1", now).await.unwrap();
        db::test_heartbeat("n2", now).await.unwrap();
        let mut online = HashMap::new();
        check_liveness(&s, &mut online).await.unwrap();
        drain(&s, |_, _| std::future::ready(true)).await.unwrap();

        // Subscriber stalls (> 30s) and nodes have no fresh heartbeats: zero node.updated events.
        let old = now - chrono::TimeDelta::seconds(crate::heartbeats::SUBSCRIBER_STALE_SECS + 5);
        db::test_heartbeat("n1", old).await.unwrap();
        db::test_heartbeat("n2", old).await.unwrap();
        s.agents.set_subscriber_updated_at(old);
        check_liveness(&s, &mut online).await.unwrap();
        let client = Client::default();
        drain(&s, client.publish()).await.unwrap();
        assert!(
            client.all().is_empty(),
            "stalled subscriber flapped nodes offline: {:?}",
            client.all()
        );

        // Subscriber recovers and n1 reports again; n2 stays silent while settling -> still no flap.
        let recovered = Utc::now();
        s.agents.record_received(recovered);
        db::test_heartbeat("n1", recovered).await.unwrap();
        check_liveness(&s, &mut online).await.unwrap();
        drain(&s, client.publish()).await.unwrap();
        assert!(
            client.all().is_empty(),
            "settling after recovery flapped n2 offline early: {:?}",
            client.all()
        );

        // Once the post-recovery listening window settles, only the truly silent node (n2) emits node.updated.
        let settled_now = Utc::now();
        s.agents.set_subscriber_state(
            settled_now - chrono::TimeDelta::seconds(orbit_proto::ONLINE_WINDOW_SECS),
            settled_now,
        );
        check_liveness(&s, &mut online).await.unwrap();
        drain(&s, client.publish()).await.unwrap();
        let events = client.all();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].1["type"], "node.updated");
        assert_eq!(events[0].1["id"], "n2");
        assert_eq!(events[0].1["data"]["agent"]["state"], "offline");
    }

    /// End to end through a real `nats-server` with the Gateway's auth callout: a client that connects with the API
    /// token receives the events; one with another token is refused. Runs when `ORBIT_TEST_NATS_SERVER` names a
    /// `nats-server` binary.
    #[laravel::test(app = crate::app::testing)]
    async fn a_nats_client_with_the_api_token_receives_events(app: Application) {
        use futures::StreamExt as _;

        let Ok(binary) = std::env::var("ORBIT_TEST_NATS_SERVER") else {
            eprintln!("ORBIT_TEST_NATS_SERVER is not set; skipping the nats-server run");
            return;
        };
        let s = state(&app).await;
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let dir = tempfile::tempdir().unwrap();
        let conf = dir.path().join("nats.conf");
        std::fs::write(
            &conf,
            format!("listen: 127.0.0.1:{port}\n{}", s.nats_keys.server_config()),
        )
        .unwrap();
        let mut server = tokio::process::Command::new(binary)
            .arg("-c")
            .arg(&conf)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let url = format!("nats://127.0.0.1:{port}");
        let mut gateway = None;
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if let Ok(c) = async_nats::ConnectOptions::with_nkey(s.nats_keys.gateway_seed())
                .connect(&url)
                .await
            {
                gateway = Some(c);
                break;
            }
        }
        let mut live = (*s).clone();
        live.nats = gateway.expect("the Gateway connects to nats-server");
        live.token = "api-token".into();
        live.subject_prefix = "orbit".into();
        tokio::spawn(crate::nats_auth::run(live.clone()));
        tokio::time::sleep(Duration::from_millis(200)).await;

        let refused = async_nats::ConnectOptions::with_token("wrong".into())
            .connect(&url)
            .await;
        assert!(refused.is_err(), "a wrong token was admitted");
        let client = async_nats::ConnectOptions::with_token("api-token".into())
            .connect(&url)
            .await
            .unwrap();
        let mut events = client.subscribe("orbit.events.>").await.unwrap();
        // The client may not publish.
        client
            .publish("orbit.events.node.updated", "forged".into())
            .await
            .unwrap();
        client.flush().await.unwrap();

        fleet(&s).await;
        let nats = live.nats.clone();
        drain(&live, |subject, payload| {
            let nats = nats.clone();
            async move { nats.publish(subject, payload.into()).await.is_ok() }
        })
        .await
        .unwrap();
        live.nats.flush().await.unwrap();
        let first = tokio::time::timeout(Duration::from_secs(5), events.next())
            .await
            .unwrap()
            .unwrap();
        let event: Value = serde_json::from_slice(&first.payload).expect("not the forged message");
        assert_eq!(event["type"], "node.created");
        server.kill().await.unwrap();
    }
}
