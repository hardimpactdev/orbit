use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use orbit_bus_client::Credentials;
use orbit_bus_client::client::{Delivery, Event, Synced};
use orbit_bus_proto::control::HubPresence;
use orbit_bus_proto::directory::{Acl, Changes, Update};
use orbit_bus_proto::{Principal, code};

use crate::fleet::*;

/// Until the Hub gives the bus a directory only the Hub comes in. After that the bus knows its nodes without the Hub.
#[tokio::test(flavor = "multi_thread")]
async fn nobody_comes_in_before_the_hub_gave_a_directory() {
    let fleet = Fleet::new();
    let bus = fleet.bus(limits());
    let early = fleet.start(&node("a"), all(&bus));
    refused(&early, code::HUB_OFFLINE).await;
    let app = fleet.client(Credentials::Ticket(fleet.ticket("7", 600)), all(&bus));
    refused(&app, code::HUB_OFFLINE).await;
    let hub = fleet.connect(&Principal::Hub, all(&bus)).await;
    sync(&hub, &fleet.directory(5, &[node("a"), user("7")])).await;
    connected(&early).await;
    connected(&app).await;
    drop((early, hub));
    fleet.connect(&node("a"), all(&bus)).await;
    let stranger = fleet.start(&node("b"), all(&bus));
    refused(&stranger, code::UNKNOWN_PRINCIPAL).await;
}

/// Another run of the Hub may count its versions anew, such as after its database was restored. Its whole directory
/// counts, and the Hub before it sends nothing any more.
#[tokio::test(flavor = "multi_thread")]
async fn the_newest_hub_owns_the_directory() {
    let fleet = Fleet::new();
    let bus = fleet.bus(limits());
    let first = fleet.connect(&Principal::Hub, all(&bus)).await;
    let known = fleet.directory(9, &[node("a"), node("b")]);
    sync(&first, &known).await;
    let a = fleet.connect(&node("a"), all(&bus)).await;
    let b = fleet.connect(&node("b"), all(&bus)).await;
    let before = connected(&a).await;

    let second = fleet.connect(&Principal::Hub, all(&bus)).await;
    let restored = fleet.directory(2, &[node("a")]);
    sync(&second, &restored).await;
    refused(&b, code::UNKNOWN_PRINCIPAL).await;
    assert_eq!(connected(&a).await, before);
    let late = fleet.directory(10, &[node("a"), node("b")]);
    let update = Update::Snapshot(late.clone());
    assert!(first.sync_directory(late.stamp(), &update).await.is_err());
    let shown = second.inspect().await.unwrap().directory.unwrap();
    assert_eq!((shown.version, shown.principals), (2, 1));
}

/// The newer Hub goes away while the older one still runs. The Hub is away then: the older one gets neither its place nor the
/// directory back.
#[tokio::test(flavor = "multi_thread")]
async fn a_replaced_hub_stays_replaced_when_the_newer_one_goes() {
    let fleet = Fleet::new();
    let bus = fleet.bus(limits());
    let first = fleet.connect(&Principal::Hub, all(&bus)).await;
    let known = fleet.directory(1, &[node("a"), node("b"), user("7")]);
    sync(&first, &known).await;
    let a = fleet.connect(&node("a"), all(&bus)).await;
    let mut hub = a.hub();
    hub.borrow_and_update();
    let second = fleet.connect(&Principal::Hub, all(&bus)).await;
    let changed = tokio::time::timeout(SOON, hub.changed()).await;
    changed.unwrap().unwrap();
    sync(&second, &fleet.directory(2, &[node("a"), user("7")])).await;
    hub.borrow_and_update();
    second.close().await;
    let changed = tokio::time::timeout(SOON, hub.changed()).await;
    changed.unwrap().unwrap();
    assert_eq!(*hub.borrow_and_update(), HubPresence::Offline);

    let later = fleet.directory(3, &[node("a"), node("b"), user("7")]);
    refused(&first, code::HUB_SUPERSEDED).await;
    for directory in [&known, &later] {
        let update = Update::Snapshot(directory.clone());
        assert!(
            first
                .sync_directory(directory.stamp(), &update)
                .await
                .is_err()
        );
    }
    let server = fleet
        .connect(&Principal::Bus("one".into()), all(&bus))
        .await;
    let shown = server.inspect().await.unwrap();
    assert_eq!(shown.hub_session_id, None);
    assert_eq!(shown.directory.unwrap().version, 2);
    let revoked = fleet.start(&node("b"), all(&bus));
    refused(&revoked, code::UNKNOWN_PRINCIPAL).await;
    // The time without a Hub runs, also for new apps, and the older Hub's end does not start it again.
    tokio::time::sleep(limits().conn_offline_grace).await;
    first.close().await;
    let app = fleet.client(Credentials::Ticket(fleet.ticket("7", 600)), all(&bus));
    refused(&app, code::HUB_OFFLINE).await;
    assert!(!hub.has_changed().unwrap());

    let third = fleet.connect(&Principal::Hub, all(&bus)).await;
    sync(&third, &fleet.directory(1, &[node("a"), user("7")])).await;
    connected(&app).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_next_version_of_the_directory_counts() {
    let fleet = Fleet::new();
    let bus = fleet.bus(limits());
    let hub = fleet.connect(&Principal::Hub, all(&bus)).await;
    let add = |base, name: &str| Changes {
        base,
        set: BTreeMap::from([(node(name), Acl::default())]),
        remove: BTreeSet::new(),
        hub_keys: None,
    };
    let first = fleet.directory(1, &[node("a")]);
    // Changes to a directory the bus never had.
    let changes = add(first.stamp(), "b");
    let second = first.with(changes.clone());
    let update = Update::Changes(changes);
    let synced = hub.sync_directory(second.stamp(), &update).await;
    assert_eq!(synced.unwrap(), Synced::Resync(None));
    sync(&hub, &first).await;
    let synced = hub.sync_directory(second.stamp(), &update).await;
    assert_eq!(synced.unwrap(), Synced::Holds(second.stamp()));
    // The same again, after its answer was lost.
    let synced = hub.sync_directory(second.stamp(), &update).await;
    assert_eq!(synced.unwrap(), Synced::Holds(second.stamp()));

    // Version 3 is missed: version 4's changes do not apply.
    let third = second.with(add(second.stamp(), "c"));
    let changes = add(third.stamp(), "d");
    let fourth = third.with(changes.clone());
    let gap = hub
        .sync_directory(fourth.stamp(), &Update::Changes(changes))
        .await;
    assert_eq!(gap.unwrap(), Synced::Resync(Some(second.stamp())));
    sync(&hub, &fourth).await;

    // Older, or the same version with other content, or content the stamp does not name.
    let mut other = fourth.clone();
    other.principals.clear();
    let mut later = fourth.clone();
    later.version = 5;
    for (stamp, directory, expected) in [
        (third.stamp(), &third, code::DIRECTORY_STALE),
        (other.stamp(), &other, code::DIRECTORY_CONFLICT),
        (later.stamp(), &fourth, code::DIRECTORY_CONFLICT),
    ] {
        let update = Update::Snapshot(directory.clone());
        assert_eq!(code_of(hub.sync_directory(stamp, &update).await), expected);
    }
    let shown = hub.inspect().await.unwrap().directory.unwrap();
    assert_eq!((shown.version, shown.principals), (4, 4));

    // Nobody but the Hub changes the directory.
    let a = fleet.connect(&node("a"), all(&bus)).await;
    later.principals.clear();
    let update = Update::Snapshot(later.clone());
    let synced = a.sync_directory(later.stamp(), &update).await;
    assert_eq!(code_of(synced), code::FORBIDDEN);
    assert_eq!(code_of(a.inspect().await), code::FORBIDDEN);
}

/// Once the bus answers the Hub, the revoked node's connection is gone, and so is every call and log it took part in.
#[tokio::test(flavor = "multi_thread")]
async fn a_revocation_is_done_before_it_is_acknowledged() {
    let fleet = Fleet::new();
    let bus = fleet.bus(limits());
    let hub = fleet.connect(&Principal::Hub, all(&bus)).await;
    sync(&hub, &fleet.directory(1, &[node("a"), node("b")])).await;
    let a = fleet.connect(&node("a"), all(&bus)).await;
    let b = fleet.connect(&node("b"), all(&bus)).await;
    let _messages = a.subscribe(">").await.unwrap();
    // Node b waits for a, a reads a log of b, and nobody ever answers.
    let _hung = a
        .serve_calls("a.hang", async |_| std::future::pending().await)
        .await
        .unwrap();
    let stopped = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stopped);
    let _log = b
        .serve_logs("b.log", move |_, log| {
            let set = SetOnDrop(Arc::clone(&flag));
            async move {
                let _set = set;
                while log.send(bytes("line")).await.is_ok() {}
                Ok(())
            }
        })
        .await
        .unwrap();
    let caller = b.clone();
    let call = tokio::spawn(async move { caller.call("a.hang", bytes(""), SOON).await });
    let mut log = a.open_log("b.log", bytes("")).await.unwrap();
    assert_eq!(log.next().await.unwrap(), Some(bytes("line")));
    eventually("the call runs", async || {
        hub.inspect().await.unwrap().streams == 7
    })
    .await;

    sync(&hub, &fleet.directory(2, &[node("b")])).await;
    // From here nothing is waited for: the answer promised it.
    let report = hub.inspect().await.unwrap();
    let left: Vec<_> = report.connections.iter().map(|c| &*c.principal).collect();
    assert_eq!(left, ["hub", "node:b"]);
    assert_eq!(report.nodes_online, ["b"]);
    // The log b serves stays registered; the call, a's log, subscription and service are over.
    assert_eq!(
        (report.streams, report.subscriptions, report.services),
        (1, 0, 1)
    );
    assert_eq!(report.counters.revoked_connections, 1);

    assert_eq!(code_of(call.await.unwrap()), code::SERVICE_LOST);
    refused(&a, code::UNKNOWN_PRINCIPAL).await;
    eventually("the log's source stops", async || {
        stopped.load(Ordering::SeqCst)
    })
    .await;
}

/// A node that may no longer serve a subject answers nothing on it any more, although it stays connected.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_loses_the_right_to_serve_ends_its_calls_and_logs() {
    let fleet = Fleet::new();
    let bus = fleet.bus(limits());
    let hub = fleet.connect(&Principal::Hub, all(&bus)).await;
    let mut directory = fleet.directory(1, &[node("a"), node("b")]);
    sync(&hub, &directory).await;
    let a = fleet.connect(&node("a"), all(&bus)).await;
    let b = fleet.connect(&node("b"), all(&bus)).await;
    let before = connected(&a).await;
    let _calls = a
        .serve_calls("a.hang", async |_| std::future::pending().await)
        .await
        .unwrap();
    let _logs = a
        .serve_logs("a.log", async |_, log| {
            while log.send(bytes("line")).await.is_ok() {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
            Ok(())
        })
        .await
        .unwrap();
    let mut log = b.open_log("a.log", bytes("")).await.unwrap();
    assert_eq!(log.next().await.unwrap(), Some(bytes("line")));
    let caller = b.clone();
    let call = tokio::spawn(async move { caller.call("a.hang", bytes(""), SOON).await });
    eventually("the call runs", async || {
        hub.inspect().await.unwrap().streams == 6
    })
    .await;

    directory.version = 2;
    let acl = directory.principals.get_mut(&node("a")).unwrap();
    acl.subscribe.clear();
    sync(&hub, &directory).await;
    let report = hub.inspect().await.unwrap();
    assert_eq!((report.streams, report.services), (0, 0));
    assert_eq!(report.connections.len(), 3);
    assert_eq!(code_of(call.await.unwrap()), code::SERVICE_LOST);
    let ended = async { while let Ok(Some(_)) = log.next().await {} };
    tokio::time::timeout(SOON, ended).await.unwrap();
    assert_eq!(connected(&a).await, before);
    let again = b.call("a.hang", bytes(""), SOON).await;
    assert_eq!(code_of(again), code::NO_SERVICE);
}

struct SetOnDrop(Arc<AtomicBool>);

impl Drop for SetOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_right_ends_what_needed_it_and_a_new_generation_the_connection() {
    let fleet = Fleet::new();
    let bus = fleet.bus(limits());
    let hub = fleet.connect(&Principal::Hub, all(&bus)).await;
    let mut directory = fleet.directory(1, &[node("a")]);
    sync(&hub, &directory).await;
    let a = fleet.start(&node("a"), all(&bus));
    let first = connected(&a).await;
    let mut kept = a.subscribe("a.>").await.unwrap();
    let mut lost = a.subscribe("b.>").await.unwrap();
    for pattern in ["", "a..b", "a.>.b"] {
        assert_eq!(code_of(a.subscribe(pattern).await), code::SUBJECT_INVALID);
    }

    directory.version = 2;
    let own = Acl {
        publish: vec!["a.>".into()],
        subscribe: vec!["a.>".into()],
        ..Acl::default()
    };
    directory.principals.insert(node("a"), own);
    sync(&hub, &directory).await;
    assert_eq!(hub.inspect().await.unwrap().streams, 1);
    let ended = tokio::time::timeout(SOON, lost.next()).await.unwrap();
    assert_eq!(code_of(ended), code::FORBIDDEN);
    assert_eq!(code_of(a.subscribe(">").await), code::FORBIDDEN);
    assert_eq!(
        code_of(a.call("b.x", bytes(""), SOON).await),
        code::FORBIDDEN
    );
    assert_eq!(code_of(a.watch_presence().await), code::FORBIDDEN);
    // A refused publication reaches nobody; the connection and the other subscription go on.
    let mut all_messages = hub.subscribe(">").await.unwrap();
    a.publish("b.x", bytes("no")).await.unwrap();
    a.publish("a.x", bytes("yes")).await.unwrap();
    for feed in [&mut all_messages, &mut kept] {
        let Event::Item(Delivery::Message { payload, .. }) = feed.next().await.unwrap() else {
            panic!("no message");
        };
        assert_eq!(payload, bytes("yes"));
    }
    assert_eq!(connected(&a).await.connection_id, first.connection_id);

    directory.version = 3;
    let own = directory.principals.get_mut(&node("a")).unwrap();
    own.generation = [2; 16];
    sync(&hub, &directory).await;
    assert_eq!(hub.inspect().await.unwrap().connections.len(), 1);
    refused(&a, code::UNKNOWN_PRINCIPAL).await;
    // The node itself is still known: a certificate of its new generation lets it in.
    let new = fleet.leaf_of(&node("a"), &[2; 16]);
    connected(&fleet.client(credentials(new), all(&bus))).await;
}

/// A revoked node may not go on asking: the calls it made are cancelled where they run. The Hub hears that the directory
/// holds only once the bus told them.
#[tokio::test(flavor = "multi_thread")]
async fn a_revocation_cancels_the_calls_of_the_revoked() {
    let fleet = Fleet::new();
    let bus = fleet.bus(limits());
    let hub = fleet.connect(&Principal::Hub, all(&bus)).await;
    let mut directory = fleet.directory(1, &[node("a"), node("b"), node("c")]);
    sync(&hub, &directory).await;
    let c = fleet.connect(&node("c"), all(&bus)).await;
    let stopped = Arc::new(AtomicU32::new(0));
    let count = Arc::clone(&stopped);
    let _serving = c
        .serve_calls("c.work", move |_| {
            let set = CountOnDrop(Arc::clone(&count));
            async move {
                let _set = set;
                std::future::pending().await
            }
        })
        .await
        .unwrap();
    let mut calls = Vec::new();
    for name in ["a", "b"] {
        let client = fleet.connect(&node(name), all(&bus)).await;
        calls.push(tokio::spawn(async move {
            client.call("c.work", bytes(""), SOON).await
        }));
    }
    eventually("both calls run", async || {
        hub.inspect().await.unwrap().streams == 5
    })
    .await;
    // One loses its place in the directory, and one only the right to call.
    directory.version = 2;
    directory.principals.remove(&node("a"));
    directory.principals.insert(node("b"), Acl::default());
    sync(&hub, &directory).await;
    eventually("both calls are cancelled", async || {
        stopped.load(Ordering::SeqCst) == 2
    })
    .await;
    for call in calls {
        call.await.unwrap().unwrap_err();
    }
}

struct CountOnDrop(Arc<AtomicU32>);

impl Drop for CountOnDrop {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}
