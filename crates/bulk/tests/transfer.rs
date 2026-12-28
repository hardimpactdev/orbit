//! Whole transfers over real sockets: direct pulls, uploads, resume, and every refusal before a byte moves.

mod support;

use orbit_bulk::code;
use orbit_bulk::identity::Principal;
use orbit_bulk::lane;
use orbit_bulk::session::BLOCK;
use orbit_bulk::staging::{Shelf, Stored};
use orbit_bulk::ticket::{Mode, Verified};
use support::{Fleet, Folder, content, flaky, listen, listen_with, node, stage};

#[tokio::test(flavor = "multi_thread")]
async fn a_pull_resumes_at_its_checkpoint_when_the_connection_breaks() {
    let (fleet, dir) = (Fleet::new(), tempfile::tempdir().unwrap());
    let source = Folder::new(&dir.path().join("a"));
    let bytes = content(BLOCK * 4 + 17);
    let stored = stage(&source.0, "export-01", &bytes);
    let address = listen(&fleet, node("a"), source).await;
    // The first connection breaks inside the third block, the second at once.
    let broken = flaky(address, vec![BLOCK as u64 * 5 / 2, 10]).await;
    let mut ticket = fleet.ticket("export-01", &stored);
    ticket.peer_endpoints = vec![broken];
    let target = Shelf::new(dir.path().join("b"));
    let (sink, report) = lane::pull(
        &fleet.verified(&ticket),
        &node("b"),
        &stored,
        &fleet.identity(&node("b")),
        target.incoming("export-01", stored.clone()).unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(report.endpoint, broken);
    assert_eq!(report.offsets, [0, 2 * BLOCK as u64]);
    assert_eq!(std::fs::read(sink.path()).unwrap(), bytes);
    assert_eq!(target.get("export-01").unwrap(), Some(stored));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dead_first_endpoint_falls_through_to_the_next() {
    let (fleet, dir) = (Fleet::new(), tempfile::tempdir().unwrap());
    let source = Folder::new(&dir.path().join("a"));
    let stored = stage(&source.0, "export-01", b"abc");
    let good = listen(&fleet, node("a"), source.clone()).await;
    // Another node answers here: its certificate is not the source's.
    let other = listen(&fleet, node("c"), source).await;
    let mut ticket = fleet.ticket("export-01", &stored);
    ticket.peer_endpoints = vec!["127.0.0.1:1".parse().unwrap(), other, good];
    let target = Shelf::new(dir.path().join("b"));
    let (_, report) = lane::pull(
        &fleet.verified(&ticket),
        &node("b"),
        &stored,
        &fleet.identity(&node("b")),
        target.incoming("export-01", stored.clone()).unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(report.endpoint, good);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_source_refuses_every_ticket_that_is_not_for_this_transfer() {
    let (fleet, dir) = (Fleet::new(), tempfile::tempdir().unwrap());
    let source = Folder::new(&dir.path().join("a"));
    let stored = stage(&source.0, "export-01", b"abc");
    let other = stage(&source.0, "export-02", b"xyz");
    let address = listen(&fleet, node("a"), source).await;
    let target = Shelf::new(dir.path().join("b"));
    let pull = async |ticket: Verified, who: &str, expected: &Stored| {
        // The dialing end checks too: name the ticket's destination here, so the listener's own check answers.
        let me = ticket.dest.clone();
        let sink = target
            .incoming(&ticket.artifact_id, expected.clone())
            .unwrap();
        lane::pull(&ticket, &me, expected, &fleet.identity(&node(who)), sink)
            .await
            .map(drop)
            .unwrap_err()
    };
    let mut good = fleet.ticket("export-01", &stored);
    good.peer_endpoints = vec![address];

    // Node c holds a valid certificate and b's ticket.
    let error = pull(fleet.verified(&good), "c", &stored).await;
    assert_eq!(error.code(), Some(code::WRONG_PEER));
    // The ticket names a missing artifact, and one whose content differs from what the ticket allows.
    let mut missing = good.clone();
    missing.artifact_id = "export-09".into();
    let error = pull(fleet.verified(&missing), "b", &stored).await;
    assert_eq!(error.code(), Some(code::MISSING));
    let mut swapped = good.clone();
    swapped.artifact_id = "export-02".into();
    let error = pull(fleet.verified(&swapped), "b", &stored).await;
    assert_eq!(error.code(), Some(code::WRONG_ARTIFACT));
    // The staged artifact is larger than the ticket's cap.
    let mut small = good.clone();
    (small.sha256, small.max_bytes) = (None, 2);
    let expected = Stored { bytes: 2, ..other };
    let error = pull(fleet.verified(&small), "b", &expected).await;
    assert_eq!(error.code(), Some(code::TOO_LARGE));
    // Nothing was written past the empty partial files.
    for name in target.names().unwrap() {
        let data = target.dir(&name).unwrap().join("data");
        assert_eq!(std::fs::metadata(data).unwrap().len(), 0, "{name}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dialer_never_uses_a_ticket_for_another_node_or_direction() {
    let (fleet, dir) = (Fleet::new(), tempfile::tempdir().unwrap());
    let shelf = Shelf::new(dir.path().to_owned());
    let stored = stage(&shelf, "export-01", b"abc");
    let ticket = fleet.verified(&fleet.ticket("export-01", &stored));
    let identity = fleet.identity(&node("b"));
    let target = Shelf::new(dir.path().join("in"));
    let sink = target.incoming("x", stored.clone()).unwrap();
    let error = lane::pull(&ticket, &node("c"), &stored, &identity, sink)
        .await
        .map(drop)
        .unwrap_err();
    assert_eq!(error.code(), Some(code::WRONG_PEER));
    let error = lane::push(&ticket, &node("a"), &stored, &identity, || {
        panic!("a refused ticket must not open the file")
    })
    .await
    .unwrap_err();
    assert_eq!(error.code(), Some(code::WRONG_PEER));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_upload_resumes_and_a_download_ticket_cannot_write() {
    let (fleet, dir) = (Fleet::new(), tempfile::tempdir().unwrap());
    let hub = Folder::new(&dir.path().join("hub"));
    let address = listen(&fleet, Principal::Hub, hub.clone()).await;
    let bytes = content(BLOCK * 3 + 5);
    let local = Shelf::new(dir.path().join("a"));
    let stored = stage(&local, "upload-01", &bytes);
    // An earlier connection left the first block behind.
    let mut partial = hub.0.incoming("upload-01", stored.clone()).unwrap();
    use orbit_bulk::session::{Block, Sink as _};
    partial.accept(Block::new(bytes[..BLOCK].to_vec())).unwrap();
    drop(partial);

    let mut ticket = fleet.ticket("upload-01", &stored);
    (ticket.mode, ticket.dest, ticket.sha256) = (Mode::HubUpload, Principal::Hub, None);
    ticket.peer_endpoints = vec![address];
    let identity = fleet.identity(&node("a"));
    let open = || Ok(local.open("upload-01").unwrap().0);
    let report = lane::push(
        &fleet.verified(&ticket),
        &node("a"),
        &stored,
        &identity,
        open,
    )
    .await
    .unwrap();
    assert_eq!(report.offsets, [BLOCK as u64]);
    assert_eq!(hub.0.get("upload-01").unwrap(), Some(stored.clone()));

    // Past the cap, nothing is opened on the Hub.
    ticket.artifact_id = "upload-02".into();
    ticket.max_bytes = 5;
    let error = lane::push(
        &fleet.verified(&ticket),
        &node("a"),
        &stored,
        &identity,
        open,
    )
    .await
    .unwrap_err();
    assert_eq!(error.code(), Some(code::TOO_LARGE));
    assert_eq!(hub.0.names().unwrap(), ["upload-01"]);
}

/// A listener checks every ticket with the key it pinned: without one, or with another Hub's, no byte moves.
#[tokio::test(flavor = "multi_thread")]
async fn a_listener_without_the_hubs_pin_serves_and_takes_nothing() {
    let (fleet, dir) = (Fleet::new(), tempfile::tempdir().unwrap());
    let source = Folder::new(&dir.path().join("a"));
    let stored = stage(&source.0, "export-01", b"abc");
    let target = Shelf::new(dir.path().join("b"));
    for (pinned, code) in [
        (None, code::HUB_KEY_MISSING),
        (Some(Fleet::other_hub_key()), code::TICKET_INVALID),
    ] {
        let address = listen_with(&fleet, node("a"), pinned, source.clone()).await;
        let mut ticket = fleet.ticket("export-01", &stored);
        ticket.peer_endpoints = vec![address];
        let error = lane::pull(
            &fleet.verified(&ticket),
            &node("b"),
            &stored,
            &fleet.identity(&node("b")),
            target.incoming("export-01", stored.clone()).unwrap(),
        )
        .await
        .map(drop)
        .unwrap_err();
        assert_eq!(error.code(), Some(code));

        let hub = Folder::new(&dir.path().join("hub"));
        ticket.peer_endpoints =
            vec![listen_with(&fleet, Principal::Hub, pinned, hub.clone()).await];
        (ticket.mode, ticket.dest, ticket.sha256) = (Mode::HubUpload, Principal::Hub, None);
        let error = lane::push(
            &fleet.verified(&ticket),
            &node("a"),
            &stored,
            &fleet.identity(&node("a")),
            || Ok(source.0.open("export-01").unwrap().0),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code(), Some(code));
        assert!(hub.0.names().unwrap().is_empty());
    }
    assert_eq!(target.get("export-01").unwrap(), None);
}

/// What a broken upload left is no artifact, and it goes with the name.
#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_upload_is_never_an_artifact() {
    use std::time::Duration;
    use tokio::io::AsyncWriteExt as _;

    let (fleet, dir) = (Fleet::new(), tempfile::tempdir().unwrap());
    let hub = Folder::new(&dir.path().join("hub"));
    let address = listen(&fleet, Principal::Hub, hub.clone()).await;
    let bytes = content(BLOCK + 5);
    let stored = stage(&Shelf::new(dir.path().join("a")), "upload-01", &bytes);
    let mut ticket = fleet.ticket("upload-01", &stored);
    (ticket.mode, ticket.dest, ticket.sha256) = (Mode::HubUpload, Principal::Hub, None);

    // The sender announces the artifact, sends one block and half of the next, and is gone.
    let mut io = orbit_bulk::net::dial(address, &Principal::Hub, &fleet.identity(&node("a")))
        .await
        .unwrap();
    let open = serde_json::json!({"push": {
        "ticket": fleet.verified(&ticket).text(), "artifact": stored,
    }});
    orbit_bulk::net::send(&mut *io, &open).await.unwrap();
    let start: serde_json::Value = orbit_bulk::net::receive(&mut *io, Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(start, serde_json::json!({"start": {"offset": 0}}));
    for (block, sent) in [(&bytes[..BLOCK], BLOCK), (&bytes[BLOCK..], 2)] {
        let length = u32::try_from(block.len()).unwrap();
        io.write_all(&length.to_be_bytes()).await.unwrap();
        io.write_all(blake3::hash(block).as_bytes()).await.unwrap();
        io.write_all(&block[..sent]).await.unwrap();
    }
    io.flush().await.unwrap();
    let data = hub.0.dir("upload-01").unwrap().join("data");
    let arrived = async || {
        while std::fs::metadata(&data).map_or(0, |data| data.len()) < BLOCK as u64 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), arrived())
        .await
        .unwrap();
    drop(io);

    assert_eq!(hub.0.get("upload-01").unwrap(), None);
    let missing = hub.0.open("upload-01").unwrap_err();
    assert_eq!(missing.code(), Some(code::MISSING));
    hub.0.remove("upload-01").unwrap();
    assert!(hub.0.names().unwrap().is_empty());
}
