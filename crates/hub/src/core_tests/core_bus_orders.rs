//! What a job makes of its node's answer is the same on both transports: a sealed order over NATS, or a signed one on a real
//! message bus.

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use laravel::Application;
use orbit_bus_proto::{fleet, order::Order};
use orbit_hub_core::db::databases as ddb;
use orbit_hub_test_support::databases::{create, pg_with_instance};
use orbit_proto::{ActionError, ActionResult, action};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::api::tests::{TestState, state};
use crate::presence::Transport;
use crate::{bus_link, db, live_bus::LiveBus};

const LIMIT: Duration = Duration::from_secs(20);

/// The agent of a server on which somebody else has every database but `broken`. It says more than it should.
fn answer(kind: &str, params: &Value) -> Result<Value, ActionError> {
    if kind != action::DATABASE_CREATE {
        return Ok(json!({}));
    }
    let (name, password) = (&params["database"], params["password"].as_str().unwrap());
    Err(if name == "broken" {
        // No code of the agent's: it holds the password.
        ActionError::coded(format!("database.{password}"), "it broke")
    } else {
        ActionError::coded(
            "database.name_conflict",
            format!("the server already holds a login or database named {name}, not {password}"),
        )
    })
}

fn app() -> Application {
    crate::app::testing_with(|state| {
        let agent = crate::bus::fake::Agent::new(answer);
        state.bus = Arc::new(
            crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
    })
}

/// A foreign database gives its reservation back and keeps its code, whatever words the order and the code share.
async fn creates(s: &TestState, instance: i64, says: &str) {
    for slug in ["data", "name", "conflict", "database", "broken"] {
        let body = json!({"slug": slug, "server": "pg", "instance_id": instance});
        let done = tokio::time::timeout(LIMIT, create(s, body)).await.unwrap();
        assert_eq!(done["status"], "failed", "{done}");
        let left = ddb::get_database(slug).await.unwrap();
        if slug == "broken" {
            assert_eq!(left.unwrap().status, "failed");
            continue;
        }
        assert_eq!(done["error_code"], "database.name_conflict", "{done}");
        assert!(left.is_none(), "{slug} is somebody else's");
        let error = done["error"].as_str().unwrap();
        assert!(
            error.starts_with(&format!("database.name_conflict: {says}")),
            "{error}"
        );
    }
}

#[laravel::test(app = app)]
async fn a_foreign_database_is_given_back_on_both_transports(app: Application) {
    let s = state(&app).await;
    let instance = pg_with_instance(&s).await;
    creates(&s, instance, "the server already holds").await;
    let agent = s.bus.agent().unwrap().clone();
    let sent = agent.runs().len();
    assert!(sent >= 5);
    ddb::delete_database(ddb::get_database("broken").await.unwrap().unwrap().id)
        .await
        .unwrap();

    db::insert_node("holder", "holder", &[], Utc::now())
        .await
        .unwrap();
    for (node, address) in [("holder", "10.44.0.21"), ("db", "10.44.0.22")] {
        db::access::set_address(node, Some(address)).await.unwrap();
    }
    db::set_role("holder", "bus", "active", Utc::now())
        .await
        .unwrap();
    let mut bus = LiveBus::down(&s, "10.44.0.21").await;
    bus.start().await;
    laravel::task::spawn(bus_link::follow((*s).clone()));
    tokio::time::timeout(LIMIT, async {
        while bus_link::usable(&s).await.is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let hub = db::hub_key::signing_key().await.unwrap().verifying_key();
    let client = bus.enroll(&s, "db").await;
    let passwords: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
    let given = Arc::clone(&passwords);
    let _serving = client
        .serve_calls(&fleet::to_node("db", fleet::ORDER), move |request| {
            let now = Utc::now().timestamp();
            let order = Order::verify(&request.payload, hub.as_bytes(), "db", now);
            let given = Arc::clone(&given);
            async move {
                let order = order?;
                let params: Value = serde_json::from_slice(&order.params).unwrap();
                given
                    .lock()
                    .unwrap()
                    .extend(params["password"].as_str().map(str::to_owned));
                let done = match answer(&order.kind, &params) {
                    Ok(output) => ActionResult::success(Uuid::nil(), output),
                    Err(error) => ActionResult::failure(Uuid::nil(), error),
                };
                Ok(serde_json::to_vec(&done).unwrap().into())
            }
        })
        .await
        .unwrap();
    tokio::time::timeout(LIMIT, async {
        while s.presence.transport("db") != Some(Transport::Bus) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    // The agent put a password into its words, so none of them stays.
    creates(&s, instance, "node db did not carry out order").await;
    assert_eq!(agent.runs().len(), sent, "all of them went over the bus");
    let passwords = passwords.lock().unwrap().clone();
    assert_eq!(passwords.len(), 5);
    let stored = db::sql(
        "SELECT coalesce(error, '') || coalesce(error_code, '') FROM operations ORDER BY rowid DESC LIMIT 5",
    );
    let stored = stored.unwrap().select().await.unwrap();
    for row in &stored {
        let shown: String = row.try_get(0).unwrap();
        assert!(
            passwords.iter().all(|password| !shown.contains(password)),
            "{shown}"
        );
    }
    let last: String = stored[0].try_get(0).unwrap();
    assert!(last.ends_with("operation.failed"), "{last}");
}
