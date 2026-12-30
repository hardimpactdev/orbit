use std::time::Duration;

use orbit_bus_client::Credentials;
use orbit_bus_client::client::{Delivery, Event, Presence};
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

/// A client's last copy ends its session, also while somebody still holds its feeds: they end, and the Hub is offline for
/// the nodes and for the apps that want in.
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_hub_is_gone_while_its_feeds_are_held() {
    let fleet = Fleet::new();
    let limits = limits();
    let bus = fleet.bus(limits);
    let hub = fleet.connect(&Principal::Hub, all(&bus)).await;
    sync(&hub, &fleet.directory(1, &[user("7"), node("a")])).await;
    let a = fleet.connect(&node("a"), all(&bus)).await;
    let before = connected(&a).await;
    let mut signal = a.hub();
    let online = signal.wait_for(|hub| *hub != HubPresence::Offline);
    tokio::time::timeout(SOON, online).await.unwrap().unwrap();
    let mut presence = hub.watch_presence().await.unwrap();
    let there = Presence {
        node: "a".into(),
        connection_id: Some(before.connection_id),
    };
    assert_eq!(presence.next().await.unwrap(), Event::Item(there));
    assert_eq!(presence.next().await.unwrap(), Event::Current);
    let mut orders = hub.subscribe("orders").await.unwrap();
    let status = hub.status();

    drop(hub);
    let ended = tokio::time::timeout(SOON, presence.next()).await;
    assert!(ended.expect("the watch ends").is_err());
    let ended = tokio::time::timeout(SOON, orders.next()).await;
    assert!(ended.expect("the subscription ends").is_err());
    assert_eq!(status.borrow().connected, None);
    let offline = signal.wait_for(|hub| *hub == HubPresence::Offline);
    tokio::time::timeout(SOON, offline).await.unwrap().unwrap();
    tokio::time::sleep(limits.conn_offline_grace + Duration::from_millis(100)).await;
    let app = fleet.client(Credentials::Ticket(fleet.ticket("7", 600)), all(&bus));
    refused(&app, code::HUB_OFFLINE).await;
    assert_eq!(a.status().borrow().connected, Some(before));
    // Held until here.
    drop((presence, orders));
}

/// A node is gone with its last connection, on a bus as it runs in a fleet. Another connection that it has stays the way to it.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_is_gone_with_its_last_connection() {
    let fleet = Fleet::new();
    let bus = fleet.bus(orbit_bus::Limits::default());
    let hub = fleet.connect(&Principal::Hub, all(&bus)).await;
    sync(&hub, &fleet.directory(1, &[node("a")])).await;
    let mut presence = hub.watch_presence().await.unwrap();
    assert_eq!(presence.next().await.unwrap(), Event::Current);
    let mut told = async || {
        let next = tokio::time::timeout(SOON, presence.next()).await.unwrap();
        let Event::Item(event) = next.unwrap() else {
            panic!("not an event");
        };
        assert_eq!(event.node, "a");
        event.connection_id
    };
    for _ in 0..2 {
        let first = fleet.connect(&node("a"), all(&bus)).await;
        let first_id = connected(&first).await.connection_id;
        assert_eq!(told().await, Some(first_id));
        let second = fleet.connect(&node("a"), all(&bus)).await;
        let second_id = connected(&second).await.connection_id;
        assert_eq!(told().await, Some(second_id));
        second.close().await;
        assert_eq!(told().await, Some(first_id));
        first.close().await;
        assert_eq!(told().await, None);
        let report = hub.inspect().await.unwrap();
        assert_eq!(report.nodes_online, Vec::<String>::new());
    }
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

/// A client that is told of another address of the bus goes there with all that it had open. One that is told of nothing new
/// about where it is stays connected.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_goes_on_with_another_certificate_and_at_another_address() {
    let fleet = Fleet::new();
    let (one, two) = (fleet.bus(limits()), fleet.bus(limits()));
    let mut hubs = Vec::new();
    for bus in [&one, &two] {
        let hub = fleet.connect(&Principal::Hub, all(bus)).await;
        sync(&hub, &fleet.directory(1, &[node("a")])).await;
        hubs.push(hub);
    }
    let a = fleet.connect(&node("a"), all(&one)).await;
    let _echo = a
        .serve_calls("echo", async |request| Ok(request.payload))
        .await
        .unwrap();
    let before = connected(&a).await;
    let config = |endpoints| orbit_bus_client::Config {
        endpoints,
        root: fleet.root.clone(),
        credentials: credentials(fleet.leaf(&node("a"))),
        tuning: tuning(),
    };
    assert!(a.renew(config(Vec::new())).is_err());
    a.renew(config([all(&two), all(&one)].concat())).unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(connected(&a).await, before);

    a.renew(config(all(&two))).unwrap();
    eventually("the client serves at the other address", async || {
        let limit = Duration::from_secs(1);
        hubs[1].call("echo", bytes("x"), limit).await.is_ok()
    })
    .await;
    assert_ne!(connected(&a).await.connection_id, before.connection_id);
    assert_eq!(a.status().borrow().reconnect_count, 1);
    eventually("the client left the first one", async || {
        hubs[0].inspect().await.unwrap().connections.len() == 1
    })
    .await;
}

/// A Hub that another one replaced is out for good. It asks, tells and answers nothing any more, and its client does not
/// come back, not even while no other Hub is there.
#[tokio::test(flavor = "multi_thread")]
async fn a_replaced_hub_is_out_for_good() {
    let fleet = Fleet::new();
    let bus = fleet.bus(limits());
    let first = fleet.connect(&Principal::Hub, all(&bus)).await;
    sync(&first, &fleet.directory(1, &[node("a")])).await;
    let a = fleet.connect(&node("a"), all(&bus)).await;
    let answers = |name: &'static str| move |_| async move { Ok(bytes(name)) };
    let ask = async || a.call("hub.state.a", bytes("?"), SOON).await;
    let _echo = a.serve_calls("a.echo", answers("a")).await.unwrap();
    let _hangs = a
        .serve_calls("a.hang", async |_| std::future::pending().await)
        .await;
    let _log = a
        .serve_logs("a.log", async |_, log| {
            while log.send(bytes("line")).await.is_ok() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Ok(())
        })
        .await;
    let mut orders = a.subscribe("a.orders").await.unwrap();
    let _old = first.serve_calls("hub.state.*", answers("first")).await;
    assert_eq!(ask().await.unwrap(), bytes("first"));
    let mut log = first.open_log("a.log", bytes("")).await.unwrap();
    assert_eq!(log.next().await.unwrap(), Some(bytes("line")));
    let caller = first.clone();
    let waiting = tokio::spawn(async move { caller.call("a.hang", bytes(""), SOON).await });

    let second = fleet.connect(&Principal::Hub, all(&bus)).await;
    refused(&first, code::HUB_SUPERSEDED).await;
    // What it had open is over.
    assert!(waiting.await.unwrap().is_err());
    while log.next().await.is_ok() {}
    // Nobody serves it, rather than the Hub that was replaced.
    assert_eq!(code_of(ask().await), code::NO_SERVICE);
    let _new = second.serve_calls("hub.state.*", answers("second")).await;
    assert_eq!(ask().await.unwrap(), bytes("second"));

    second.close().await;
    eventually("the newer Hub is gone", async || {
        code_of(ask().await) == code::NO_SERVICE
    })
    .await;
    // Its place is free, and the former one had time enough to try for it several times.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(*a.hub().borrow(), HubPresence::Offline);
    assert!(first.call("a.echo", bytes(""), SOON).await.is_err());
    assert!(first.publish("a.orders", bytes("forged")).await.is_err());
    assert!(first.open_log("a.log", bytes("")).await.is_err());

    let third = fleet.connect(&Principal::Hub, all(&bus)).await;
    third.publish("a.orders", bytes("go")).await.unwrap();
    let Event::Item(Delivery::Message { payload, .. }) = orders.next().await.unwrap() else {
        panic!("no message");
    };
    assert_eq!(payload, bytes("go"));
}
