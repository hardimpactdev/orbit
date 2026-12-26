use std::time::Duration;

use orbit_bus_client::client::{Event, Presence};
use orbit_bus_proto::control::HubPresence;
use orbit_bus_proto::{Principal, code};

use crate::fleet::*;

/// The Hub restarts five times. No node's connection notices more than the signals, and a known node comes in while the
/// Hub is away.
#[tokio::test(flavor = "multi_thread")]
async fn no_node_disconnects_when_the_hub_restarts() {
    let fleet = Fleet::new();
    let bus = fleet.bus(limits());
    let names = ["a", "b", "c", "d"].map(node);
    let mut hub = fleet.connect(&Principal::Hub, all(&bus)).await;
    sync(&hub, &fleet.directory(1, &names)).await;
    let nodes = [
        fleet.connect(&names[0], all(&bus)).await,
        fleet.connect(&names[1], all(&bus)).await,
        fleet.connect(&names[2], all(&bus)).await,
    ];
    let mut before = Vec::new();
    let mut signals = Vec::new();
    for node in &nodes {
        before.push(connected(node).await);
        signals.push(node.hub());
    }
    let mut late = None;
    let mut sessions = Vec::new();
    for round in 0..5 {
        for signal in &mut signals {
            let online = signal.wait_for(|hub| *hub != HubPresence::Offline);
            let online = *tokio::time::timeout(SOON, online).await.unwrap().unwrap();
            let HubPresence::Online { hub_session_id } = online else {
                unreachable!()
            };
            sessions.push(hub_session_id);
        }
        drop(hub);
        for signal in &mut signals {
            let offline = signal.wait_for(|hub| *hub == HubPresence::Offline);
            tokio::time::timeout(SOON, offline).await.unwrap().unwrap();
        }
        if round == 2 {
            let d = fleet.connect(&names[3], all(&bus)).await;
            assert_eq!(*d.hub().borrow(), HubPresence::Offline);
            // The nodes also work with each other without the Hub.
            let _echo = d
                .serve_calls("d.echo", async |request| Ok(request.payload))
                .await
                .unwrap();
            let answer = nodes[0].call("d.echo", bytes("hi"), SOON).await.unwrap();
            assert_eq!(answer, bytes("hi"));
            late = Some((connected(&d).await, d));
        }
        hub = fleet.connect(&Principal::Hub, all(&bus)).await;
    }
    sessions.dedup();
    assert_eq!(sessions.len(), 5, "each Hub has a session of its own");
    let (late, d) = late.unwrap();
    before.push(late);
    for (node, before) in nodes.iter().chain([&d]).zip(&before) {
        let status = node.status().borrow().clone();
        assert_eq!(status.connected.as_ref(), Some(before));
        assert_eq!(status.reconnect_count, 0);
    }
    let report = hub.inspect().await.unwrap();
    assert_eq!(report.nodes_online, ["a", "b", "c", "d"]);
    assert_eq!(report.connections.len(), 5);
}

/// A node that comes back within the grace time was never offline.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_is_offline_only_after_the_grace_time() {
    let fleet = Fleet::new();
    let limits = limits();
    let bus = fleet.bus(limits);
    let hub = fleet.connect(&Principal::Hub, all(&bus)).await;
    sync(&hub, &fleet.directory(1, &[node("a")])).await;
    let mut presence = hub.watch_presence().await.unwrap();
    assert_eq!(presence.next().await.unwrap(), Event::Current);
    for _ in 0..2 {
        let a = fleet.connect(&node("a"), all(&bus)).await;
        let id = connected(&a).await.connection_id;
        // The connection that ended is still the newest one until then.
        loop {
            let Event::Item(event) = presence.next().await.unwrap() else {
                panic!("not an event");
            };
            assert!(event.connection_id.is_some(), "the node went offline");
            if event.connection_id == Some(id) {
                break;
            }
        }
    }
    let left = std::time::Instant::now();
    let offline = Presence {
        node: "a".into(),
        connection_id: None,
    };
    loop {
        let next = tokio::time::timeout(SOON, presence.next()).await.unwrap();
        if next.unwrap() == Event::Item(offline.clone()) {
            break;
        }
    }
    assert!(left.elapsed() + Duration::from_millis(50) >= limits.node_grace);
}

/// A client whose bus restarts comes back on its own and goes on with what it had open.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_goes_on_after_the_bus_restarts() {
    let fleet = Fleet::new();
    let bus = fleet.bus(limits());
    let hub = fleet.connect(&Principal::Hub, all(&bus)).await;
    sync(&hub, &fleet.directory(1, &[node("a")])).await;
    let a = fleet.connect(&node("a"), all(&bus)).await;
    let before = connected(&a).await;
    let mut messages = a.subscribe("orders").await.unwrap();
    let _echo = a
        .serve_calls("echo", async |request| Ok(request.payload))
        .await
        .unwrap();
    let address = bus.address;
    bus.stop().await;

    // The bus kept nothing: nobody comes in before the Hub gave it a directory again.
    let _bus = fleet.bus_again(address).await;
    refused(&a, code::HUB_OFFLINE).await;
    let returned = hub
        .status()
        .wait_for(|s| s.reconnect_count == 1)
        .await
        .is_ok();
    assert!(returned);
    connected(&hub).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(a.status().borrow().connected, None);
    sync(&hub, &fleet.directory(1, &[node("a")])).await;
    let mut status = a.status();
    let back = status.wait_for(|status| status.reconnect_count == 1 && status.connected.is_some());
    let back = tokio::time::timeout(SOON, back).await.unwrap().unwrap();
    let connection = back.connected.clone().unwrap();
    drop(back);
    assert_ne!(connection.connection_id, before.connection_id);
    let interrupted = tokio::time::timeout(SOON, messages.next()).await.unwrap();
    assert_eq!(interrupted.unwrap(), Event::Interrupted);
    eventually("the node serves again", async || {
        hub.call("echo", bytes("x"), Duration::from_secs(1))
            .await
            .is_ok()
    })
    .await;
    hub.publish("orders", bytes("go")).await.unwrap();
    assert!(matches!(messages.next().await.unwrap(), Event::Item(_)));
}
