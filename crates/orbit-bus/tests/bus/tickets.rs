use std::time::Duration;

use ed25519_dalek::{Signer as _, SigningKey};
use orbit_bus::Limits;
use orbit_bus_client::{Client, Credentials};
use orbit_bus_proto::{Principal, code};

use crate::fleet::*;

#[tokio::test(flavor = "multi_thread")]
async fn a_ticket_lets_its_user_in_until_it_ends() {
    let (fleet, dir) = (Fleet::new(), tempfile::tempdir().unwrap());
    let bus = fleet.bus(dir.path(), limits()).await;
    let hub = fleet.connect(&Principal::Hub, all(&bus)).await;
    let mut directory = fleet.directory(1, &[user("7"), user("8"), node("a")]);
    sync(&hub, &directory).await;
    let with = |ticket: Vec<u8>, transport| {
        fleet.client(Credentials::Ticket(ticket), over(&bus, transport))
    };
    let good = fleet.ticket("7", 600);
    let mut tampered = good.clone();
    *tampered.last_mut().unwrap() ^= 1;
    // The Hub's own signature, over what it signs for transfers.
    let claims = &good[64..];
    let transfer = [&b"orbit-transfer-ticket:v1\0"[..], claims].concat();
    let transfer = [&fleet.hub_key.sign(&transfer).to_bytes(), claims].concat();
    let stranger = SigningKey::from_bytes(&[9; 32]);
    for transport in BOTH {
        let app = with(good.clone(), transport);
        let status = connected(&app).await;
        assert_eq!((status.principal, status.transport), (user("7"), transport));
        for (ticket, expected) in [
            (fleet.ticket("7", -1), code::TICKET_EXPIRED),
            (tampered.clone(), code::TICKET_INVALID),
            (transfer.clone(), code::TICKET_INVALID),
            (ticket_by(&stranger, "7", 1, 600), code::TICKET_INVALID),
            (ticket_by(&fleet.hub_key, "7", 0, 600), code::TICKET_INVALID),
            (ticket_by(&fleet.hub_key, "7", 2, 600), code::TICKET_INVALID),
            (fleet.ticket("9", 600), code::UNKNOWN_PRINCIPAL),
        ] {
            refused(&with(ticket, transport), expected).await;
        }
    }

    // A newer ticket keeps the same connection past the first one's end; without one the connection ends.
    let quick: Vec<Client> = (0..2)
        .map(|_| with(fleet.ticket("7", 3), BOTH[0]))
        .collect();
    let before = connected(&quick[0]).await;
    connected(&quick[1]).await;
    let other = quick[0].refresh_ticket(fleet.ticket("8", 600)).await;
    assert_eq!(code_of(other), code::TICKET_INVALID);
    quick[0]
        .refresh_ticket(fleet.ticket("7", 600))
        .await
        .unwrap();
    let mut status = quick[1].status();
    let ended = status.wait_for(|status| status.last_error.is_some());
    let ended = tokio::time::timeout(SOON, ended).await.unwrap().unwrap();
    let error = ended.last_error.clone().unwrap();
    drop(ended);
    assert_eq!(error.code(), Some(code::TICKET_EXPIRED));
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let status = quick[0].status().borrow().clone();
    assert_eq!(status.connected, Some(before));
    assert_eq!(status.reconnect_count, 0);

    // The Hub drops the key: whoever came with it is gone when the bus answers.
    directory.version = 2;
    directory.hub_keys = [stranger.verifying_key().to_bytes()].into();
    sync(&hub, &directory).await;
    let report = hub.inspect().await.unwrap();
    assert_eq!(report.connections.len(), 1);
}

/// A Hub that was restored from a backup may have forgotten whom it revoked, and still have its key. Its new epoch ends
/// every ticket of before, also one that is in use.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_epoch_ends_the_tickets_of_the_one_before() {
    let (fleet, dir) = (Fleet::new(), tempfile::tempdir().unwrap());
    let bus = fleet.bus(dir.path(), limits()).await;
    let hub = fleet.connect(&Principal::Hub, all(&bus)).await;
    let mut directory = fleet.directory(1, &[user("7"), node("a")]);
    sync(&hub, &directory).await;
    let old = || Credentials::Ticket(fleet.ticket("7", 600));
    let apps = BOTH.map(|transport| fleet.client(old(), over(&bus, transport)));
    for app in &apps {
        connected(app).await;
    }
    let a = fleet.connect(&node("a"), all(&bus)).await;
    let before = connected(&a).await;

    directory.fleet_epoch = 2;
    sync(&hub, &directory).await;
    let left = hub.inspect().await.unwrap().connections;
    let left: Vec<_> = left.iter().map(|c| c.principal.as_str()).collect();
    assert_eq!(left, ["hub", "node:a"]);
    for app in &apps {
        refused(app, code::TICKET_INVALID).await;
    }
    assert_eq!(connected(&a).await, before);

    let new = ticket_by(&fleet.hub_key, "7", 2, 600);
    let app = fleet.client(Credentials::Ticket(new), all(&bus));
    connected(&app).await;
    let renewed = app.refresh_ticket(fleet.ticket("7", 900)).await;
    assert_eq!(code_of(renewed), code::TICKET_INVALID);
}

/// Without the Hub, people's apps stay connected and new ones come in only for a while. Nodes always do.
#[tokio::test(flavor = "multi_thread")]
async fn new_apps_wait_for_a_hub_that_is_away_for_long() {
    let (fleet, dir) = (Fleet::new(), tempfile::tempdir().unwrap());
    let limits = Limits {
        conn_offline_grace: Duration::from_secs(1),
        ..limits()
    };
    let bus = fleet.bus(dir.path(), limits).await;
    let hub = fleet.connect(&Principal::Hub, all(&bus)).await;
    sync(&hub, &fleet.directory(1, &[user("7"), node("a")])).await;
    let app = || fleet.client(Credentials::Ticket(fleet.ticket("7", 600)), all(&bus));
    let early = app();
    let before = connected(&early).await;
    drop(hub);
    let within = app();
    connected(&within).await;

    tokio::time::sleep(Duration::from_millis(1500)).await;
    let late = app();
    refused(&late, code::HUB_OFFLINE).await;
    fleet.connect(&node("a"), all(&bus)).await;
    let status = early.status().borrow().clone();
    assert_eq!(status.connected, Some(before));
    assert_eq!(status.reconnect_count, 0);

    let _hub = fleet.connect(&Principal::Hub, all(&bus)).await;
    connected(&late).await;
}
