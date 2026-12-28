//! What a node tells and asks the Hub over NATS, it can tell and ask over the message bus.

use std::collections::BTreeSet;

use chrono::Utc;
use laravel::Application;
use orbit_ai_forwarder::{AccessState, CredentialDecision, CredentialRequest};
use orbit_hub_core::{asks, egress::BusRequests, nats_auth};
use orbit_proto::ask;

use crate::api::tests::state;
use crate::{AppState, db};

/// The Hub as it is once it started: it answers everything, and the AI Router's part of it is off.
async fn started(app: &Application) -> AppState {
    let state: AppState = (*state(app).await).clone();
    crate::app::answer_over_bus(&state, BusRequests::closed());
    crate::extensions::reconcile_runtime("ai-router").await;
    state
}

/// The list of what a node may publish over NATS is what `nats-server` enforces, so whatever is new there shows here.
#[laravel::test(app = crate::app::testing)]
async fn the_bus_takes_everything_a_node_may_tell_or_ask_the_hub_over_nats(app: Application) {
    let state = started(&app).await;
    let expected: BTreeSet<_> = ask::all().collect();
    let answered: BTreeSet<_> = state.asks.names().into_iter().collect();
    assert_eq!(answered, expected);

    let (publish, _) = nats_auth::node_permissions("alt", "a", true);
    let mut endpoints = BTreeSet::new();
    for subject in &publish {
        match subject.strip_prefix("alt.agent.a.") {
            // An order's result. Over the bus it is the answer to the order, which the Hub sends.
            Some("receipts") => {}
            Some(endpoint) => {
                assert!(ask::for_endpoint(endpoint).is_some(), "{subject}");
                endpoints.insert(endpoint);
            }
            None => {
                let elsewhere = [
                    // Its orders, which the Hub sends.
                    "$JS.API.CONSUMER.INFO.ALT_ORDERS.node-a",
                    "$JS.API.CONSUMER.MSG.NEXT.ALT_ORDERS.node-a",
                    "$JS.ACK.ALT_ORDERS.node-a.>",
                    // Live logs, which the Hub opens.
                    "alt.logs.a.>",
                    // Its exports, which move over the bulk lane without NATS.
                    "$O.alt-out-a.>",
                    // Older agents' heartbeat, which the Hub does not read.
                    "$KV.alt_presence.a",
                    // Its state: `ask::STATE`.
                    "$KV.alt_node_state.a",
                ];
                assert!(elsewhere.contains(&subject.as_str()), "{subject}");
            }
        }
    }
    let known: BTreeSet<_> = ask::NODE_ENDPOINTS.iter().map(|(name, _)| *name).collect();
    assert_eq!(endpoints, known);
}

/// Every request is refused for whoever is not a node with the key of now, before anything reads it.
#[laravel::test(app = crate::app::testing)]
async fn the_bus_answers_nobody_the_records_do_not_know(app: Application) {
    let state = started(&app).await;
    db::insert_node("keyless", "10.44.0.31", &[], Utc::now())
        .await
        .unwrap();
    for what in ask::all() {
        for node in ["stranger", "keyless"] {
            let refused = state.asks.test_ask(what, node, "synthetic-secret").await;
            assert_eq!(refused.unwrap_err().code, asks::UNKNOWN_NODE, "{what}");
        }
    }
}

/// The AI Router's part, as over NATS: its state and its refusals go to every node, a credential only to one that runs
/// Instances, and forwarding is active only while the Hub serves models.
#[laravel::test(app = crate::app::testing)]
async fn the_ai_router_answers_over_the_bus(app: Application) {
    let state = started(&app).await;
    for (node, roles) in [("dev", vec!["app-dev".to_owned()]), ("other", Vec::new())] {
        db::insert_node(node, node, &roles, Utc::now())
            .await
            .unwrap();
        db::set_nats_key(node, node).await.unwrap();
    }
    db::set_role("dev", "app-dev", "active", Utc::now())
        .await
        .unwrap();
    let instance =
        orbit_hub_test_support::instance_on("dev", "shop", "laravel-app", "active").await;
    let access = async |node: &str| {
        let answer = state.asks.test_ask(ask::MODEL_ACCESS, node, "").await;
        serde_json::from_slice::<AccessState>(&answer.unwrap()).unwrap()
    };
    let (first, second) = (access("dev").await, access("other").await);
    assert_eq!(first.version.hub, second.version.hub);
    assert!(first.version.revision < second.version.revision);
    assert!(first.router.is_none() && !first.router_pending);

    let request = CredentialRequest::Fetch {
        instance_id: instance,
    };
    let request = serde_json::to_vec(&request).unwrap();
    let credential = async |node: &str, payload: Vec<u8>| {
        let answer = state.asks.test_ask(ask::MODEL_CREDENTIAL, node, payload);
        serde_json::from_slice::<CredentialDecision>(&answer.await.unwrap()).unwrap()
    };
    let granted = credential("dev", request.clone()).await;
    let CredentialDecision::Issued { instance_id, .. } = granted else {
        panic!("the Instance's own node gets its credential");
    };
    assert_eq!(instance_id, instance);
    for (node, payload) in [("other", request), ("dev", b"synthetic-secret".to_vec())] {
        let denied = credential(node, payload).await;
        assert!(matches!(denied, CredentialDecision::InstanceDenied));
    }

    let inactive = state.asks.test_ask(ask::MODEL_FORWARDING, "dev", "").await;
    assert_eq!(inactive.unwrap_err().code, asks::DENIED);
}
