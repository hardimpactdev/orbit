//! The DNS health regression matrix over `node:show` and `doctor`: private DNS, public DNS, the broker and the active
//! private route read apart, and none of them is claimed healthy or verified without fresh evidence.

use axum::http::{Method, StatusCode};
use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use laravel::Application;
use orbit_hub_test_support::{SERVING_IP, TestState, call, record_serving, state};
use orbit_proto::state::NodeState;
use serde_json::{Value, json};

use crate::{db, presence};

const NODE: &str = "beast";

fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// A private probe of `hub.orbit` through the peer's split DNS link.
fn private(outcome: &str, addresses: Option<&[&str]>, at: DateTime<Utc>) -> Value {
    json!({
        "source": "peer_link",
        "resolver": "10.44.0.2:53",
        "name": "hub.orbit",
        "outcome": outcome,
        "addresses": addresses,
        "observed_at": stamp(at),
    })
}

/// A public probe of a fixed name through the host resolver.
fn public(outcome: &str, at: DateTime<Utc>) -> Value {
    json!({
        "source": "host_resolver",
        "resolver": "127.0.0.53:53",
        "name": "example.com",
        "outcome": outcome,
        "addresses": (outcome == "resolved").then_some(["93.184.215.14"]),
        "observed_at": stamp(at),
    })
}

fn report(broker: &str, dns_resolution: Value, at: DateTime<Utc>) -> NodeState {
    serde_json::from_value(json!({
        "node": NODE, "observed_at": at, "roles": {}, "tools": {}, "settings": "",
        "role_settings": orbit_proto::RoleSettings::default().digest(),
        "reboot_required": false,
        "broker": {"state": broker, "target": "nats://10.44.0.1:4222", "observed_at": stamp(at)},
        "dns_resolution": dns_resolution,
    }))
    .unwrap()
}

/// An online managed node and the serving host whose address `hub.orbit` answers.
async fn online(app: &Application) -> TestState {
    record_serving().await;
    let state = state(app).await;
    db::insert_node(NODE, "host", &[], Utc::now())
        .await
        .unwrap();
    presence::test_seen(NODE, "0.1.0", Utc::now())
        .await
        .unwrap();
    state
}

/// `node:show` and `doctor`, which must agree on every observation.
async fn read(state: &TestState) -> Value {
    let (status, show) = call(state, Method::GET, &format!("/api/v1/nodes/{NODE}"), None).await;
    assert_eq!(status, StatusCode::OK, "{show}");
    let (status, doctor) = call(
        state,
        Method::GET,
        &format!("/api/v1/nodes/{NODE}/doctor"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{doctor}");
    for field in ["broker", "dns_resolution", "private_route"] {
        assert_eq!(show["data"][field], doctor["data"][field], "{field}");
    }
    // Network and DNS observations never become drift: an online node stays healthy whatever they read.
    if doctor["data"]["online"] == true {
        assert_eq!(doctor["data"]["health"], "healthy", "{doctor}");
    }
    assert!(
        doctor["data"]["drift"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| !["dns_resolution", "private_route", "broker"]
                .contains(&item["family"].as_str().unwrap_or_default())),
        "{doctor}"
    );
    doctor["data"].clone()
}

fn read_of(signal: &Value) -> (&str, &Value) {
    (signal["status"].as_str().unwrap(), &signal["reason"])
}

#[laravel::test(app = crate::app::testing)]
async fn dns_health_broker_connected_private_dns_failed(app: Application) {
    let state = online(&app).await;
    let now = Utc::now();
    let dns = json!({"private": private("timeout", None, now), "public": public("resolved", now)});
    state.node_states.record(report("connected", dns, now), now);
    let node = read(&state).await;

    assert_eq!(read_of(&node["broker"]), ("ok", &Value::Null));
    let private = &node["dns_resolution"]["private"];
    assert_eq!(read_of(private), ("failing", &json!("resolution_failed")));
    assert_eq!(private["outcome"], "timeout");
    assert_eq!(private["source"], "peer_link");
    assert_eq!(private["resolver"], "10.44.0.2:53");
    assert_eq!(
        read_of(&node["dns_resolution"]["public"]),
        ("ok", &Value::Null)
    );
    // A failed private probe observes no route: unknown, never verified and never a mismatch.
    let route = &node["private_route"];
    assert_eq!(read_of(route), ("unknown", &json!("route_unobserved")));
    assert_eq!(route["verified"], false);
    assert_eq!(route["observed"], Value::Null);
    assert_eq!(route["intended"], SERVING_IP.to_string());
}

#[laravel::test(app = crate::app::testing)]
async fn dns_health_broker_connected_public_dns_failed_independently(app: Application) {
    let state = online(&app).await;
    let now = Utc::now();
    let serving = SERVING_IP.to_string();
    for outcome in ["serv_fail", "nx_domain", "unreachable"] {
        let dns = json!({
            "private": private("resolved", Some(&[serving.as_str()]), now),
            "public": public(outcome, now),
        });
        state.node_states.record(report("connected", dns, now), now);
        let node = read(&state).await;
        assert_eq!(read_of(&node["broker"]), ("ok", &Value::Null));
        let public = &node["dns_resolution"]["public"];
        assert_eq!(
            read_of(public),
            ("failing", &json!("resolution_failed")),
            "{outcome}"
        );
        assert_eq!(public["outcome"], outcome);
        assert_eq!(public["source"], "host_resolver");
        assert_eq!(public["addresses"], Value::Null);
        // The private side is untouched by the public outage.
        assert_eq!(
            read_of(&node["dns_resolution"]["private"]),
            ("ok", &Value::Null)
        );
        let route = &node["private_route"];
        assert_eq!(read_of(route), ("ok", &Value::Null), "{outcome}");
        assert_eq!(route["verified"], true);
        assert_eq!(route["observed"], json!([serving]));
        assert_eq!(route["resolver"], "10.44.0.2:53");
    }
}

#[laravel::test(app = crate::app::testing)]
async fn dns_health_broker_disconnected_preserves_healthy_dns(app: Application) {
    let state = online(&app).await;
    let now = Utc::now();
    let serving = SERVING_IP.to_string();
    let dns = json!({
        "private": private("resolved", Some(&[serving.as_str()]), now),
        "public": public("resolved", now),
    });
    for broker in ["disconnected", "pending"] {
        state
            .node_states
            .record(report(broker, dns.clone(), now), now);
        let node = read(&state).await;
        assert_eq!(read_of(&node["broker"]).0, "failing", "{broker}");
        assert_eq!(node["broker"]["state"], broker);
        // A broker outage is not a DNS outage: both probes and the route stay healthy.
        for side in ["private", "public"] {
            assert_eq!(
                read_of(&node["dns_resolution"][side]),
                ("ok", &Value::Null),
                "{broker} {side}"
            );
        }
        assert_eq!(read_of(&node["private_route"]), ("ok", &Value::Null));
        assert_eq!(node["private_route"]["verified"], true);
    }
}

#[laravel::test(app = crate::app::testing)]
async fn dns_health_expired_evidence_reports_unknown(app: Application) {
    let state = online(&app).await;
    let now = Utc::now();
    let serving = SERVING_IP.to_string();
    let healthy = |at| {
        json!({
            "private": private("resolved", Some(&[serving.as_str()]), at),
            "public": public("timeout", at),
        })
    };
    let assert_unknown = |node: &Value, reason: &str| {
        for side in ["private", "public"] {
            let probe = &node["dns_resolution"][side];
            assert_eq!(read_of(probe), ("unknown", &json!(reason)), "{side}");
            // An expired result is never shown as current.
            assert_eq!(probe["outcome"], Value::Null, "{side}");
            assert_eq!(probe["addresses"], Value::Null, "{side}");
        }
        let route = &node["private_route"];
        assert_eq!(read_of(route), ("unknown", &json!(reason)));
        assert_eq!(route["verified"], false);
        assert_eq!(route["observed"], Value::Null);
    };

    // Probes sampled long before their report are stale.
    let old = now - TimeDelta::seconds(75);
    state
        .node_states
        .record(report("connected", healthy(old), now), now);
    assert_unknown(&read(&state).await, "stale_observation");

    // A report older than 75 s still counts as current while the node is online.
    let since = now - TimeDelta::hours(1);
    state
        .node_states
        .record(report("connected", healthy(since), since), since);
    let quiet = read(&state).await;
    assert_eq!(
        read_of(&quiet["dns_resolution"]["private"]),
        ("ok", &Value::Null)
    );
    assert_eq!(
        read_of(&quiet["dns_resolution"]["public"]),
        ("failing", &json!("resolution_failed"))
    );
    assert_eq!(read_of(&quiet["private_route"]), ("ok", &Value::Null));
    assert_eq!(quiet["private_route"]["verified"], true);

    // Without any stored report at all, the online node reports no_report.
    state.node_states.forget(NODE);
    assert_unknown(&read(&state).await, "no_report");

    // A report without probes, from an older Orbit Agent, is not reported.
    let mut legacy = report("connected", Value::Null, now);
    legacy.dns_resolution = None;
    state.node_states.record(legacy, now);
    assert_unknown(&read(&state).await, "not_reported");

    // A probe that found no resolver sent no query: unknown, never failing.
    let dns = json!({
        "private": {"name": "hub.orbit", "observed_at": stamp(now)},
        "public": {"name": "example.com", "observed_at": stamp(now)},
    });
    state.node_states.record(report("connected", dns, now), now);
    let node = read(&state).await;
    for side in ["private", "public"] {
        assert_eq!(
            read_of(&node["dns_resolution"][side]),
            ("unknown", &json!("no_resolver"))
        );
    }
    assert_eq!(node["private_route"]["verified"], false);

    // A fresh report behind an expired presence heartbeat is unknown too.
    state
        .node_states
        .record(report("connected", healthy(now), now), now);
    state.presence.forget(NODE);
    assert_unknown(&read(&state).await, "offline");
}

#[laravel::test(app = crate::app::testing)]
async fn dns_health_private_route_transition_mismatch_is_not_verified(app: Application) {
    let state = online(&app).await;
    let now = Utc::now();
    let serving = SERVING_IP.to_string();
    let previous = "10.44.0.9";
    let with = |addresses: &[&str]| {
        report(
            "connected",
            json!({
                "private": private("resolved", Some(addresses), now),
                "public": public("resolved", now),
            }),
            now,
        )
    };

    // Mid-transition the Node's resolver still answers the previous destination: private DNS works, but the route
    // is a measured mismatch and is not verified.
    assert!(state.node_states.record(with(&[previous]), now));
    let node = read(&state).await;
    assert_eq!(
        read_of(&node["dns_resolution"]["private"]),
        ("ok", &Value::Null)
    );
    let route = &node["private_route"];
    assert_eq!(read_of(route), ("failing", &json!("route_mismatch")));
    assert_eq!(route["verified"], false);
    assert_eq!(route["observed"], json!([previous]));
    assert_eq!(route["intended"], serving);
    assert_eq!(route["name"], "hub.orbit");

    // Both destinations at once is still no verified route.
    assert!(
        state
            .node_states
            .record(with(&[serving.as_str(), previous]), now)
    );
    let route = read(&state).await["private_route"].clone();
    assert_eq!(read_of(&route), ("failing", &json!("route_mismatch")));
    assert_eq!(route["verified"], false);

    // Once only the intended destination answers, the route is verified, and that change moves `node.updated`.
    assert!(state.node_states.record(with(&[serving.as_str()]), now));
    let route = read(&state).await["private_route"].clone();
    assert_eq!(read_of(&route), ("ok", &Value::Null));
    assert_eq!(route["verified"], true);
    // A later probe with the same answer only advances sampling times: no change.
    let later = now + TimeDelta::seconds(30);
    let mut again = with(&[serving.as_str()]);
    again.observed_at = later;
    let resolution = again.dns_resolution.as_mut().unwrap();
    for probe in [&mut resolution.private, &mut resolution.public] {
        probe.as_mut().unwrap().observed_at = Some(stamp(later));
    }
    assert!(!state.node_states.record(again, later));

    // An agent from before the Hub's name changed asks its former name: the same route, just as verified.
    let mut older = with(&[serving.as_str()]);
    older
        .dns_resolution
        .as_mut()
        .unwrap()
        .private
        .as_mut()
        .unwrap()
        .name = Some(orbit_hub_core::vpn_zone::LEGACY_HUB_NAME.into());
    state.node_states.record(older, now);
    let route = read(&state).await["private_route"].clone();
    assert_eq!(read_of(&route), ("ok", &Value::Null));
    assert_eq!(route["name"], orbit_hub_core::vpn_zone::LEGACY_HUB_NAME);
}
