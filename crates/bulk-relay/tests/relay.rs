//! Transfers through a running relay: joined ends, refused ends, bounded memory, and a Hub that is gone.

#[path = "../../bulk/tests/support/mod.rs"]
mod support;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use orbit_bulk::code;
use orbit_bulk::identity::Principal;
use orbit_bulk::lane::{self, Path, Server};
use orbit_bulk::rendezvous::{Side, join};
use orbit_bulk::session::BLOCK;
use orbit_bulk::staging::Shelf;
use orbit_bulk::ticket::Verified;
use orbit_bulk_relay::{Relay, Rules};
use support::{Fleet, Folder, Slow, content, flaky, node, stage};
use tokio::net::TcpListener;

async fn relay(fleet: &Fleet) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let identity = fleet.identity(&Principal::Relay);
    let rules = Rules {
        hub_keys: [fleet.hub_key()].into(),
        ..Rules::default()
    };
    tokio::spawn(Relay::new(rules).listen(listener, identity));
    address
}

fn wait_at(fleet: &Fleet, relay: SocketAddr, ticket: &Verified, folder: Arc<Folder>) {
    let identity = fleet.identity(&node("a"));
    let server = Server::new(node("a"), fleet.hub_key(), folder);
    tokio::spawn(server.wait_at_relay(relay, ticket.clone(), move || {
        std::future::ready(Ok(identity.clone()))
    }));
}

/// No listener of the source is reachable, and nothing here plays the Hub: the relay needs only the pinned key.
#[tokio::test(flavor = "multi_thread")]
async fn a_blocked_pull_resumes_through_the_relay() {
    let (fleet, dir) = (Fleet::new(), tempfile::tempdir().unwrap());
    let source = Folder::new(&dir.path().join("a"));
    let bytes = content(BLOCK * 4 + 3);
    let stored = stage(&source.0, "export-01", &bytes);
    let relay = relay(&fleet).await;
    let broken = flaky(relay, vec![BLOCK as u64 * 5 / 2]).await;
    let mut ticket = fleet.ticket("export-01", &stored);
    ticket.peer_endpoints = vec!["127.0.0.1:1".parse().unwrap()];
    ticket.relay_endpoints = vec![broken];
    let ticket = fleet.verified(&ticket);
    wait_at(&fleet, relay, &ticket, source);
    let target = Shelf::new(dir.path().join("b"));
    let (sink, report) = lane::pull(
        &ticket,
        &node("b"),
        &stored,
        &fleet.identity(&node("b")),
        target.incoming("export-01", stored.clone()).unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(report.path, Path::Relay(broken));
    assert_eq!(report.offsets, [0, 2 * BLOCK as u64]);
    assert_eq!(std::fs::read(sink.path()).unwrap(), bytes);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_relay_joins_only_the_ticket_s_own_ends() {
    let (fleet, dir) = (Fleet::new(), tempfile::tempdir().unwrap());
    let stored = stage(&Shelf::new(dir.path().to_owned()), "export-01", b"abc");
    let relay = relay(&fleet).await;
    let good = fleet.ticket("export-01", &stored);
    let refused = async |ticket: &Verified, who: &str, side| {
        let identity = fleet.identity(&node(who));
        join(relay, ticket, side, &identity, Duration::from_secs(5))
            .await
            .map(drop)
            .unwrap_err()
    };
    let ticket = fleet.verified(&good);
    let error = refused(&ticket, "c", Side::Dest).await;
    assert_eq!(error.code(), Some(code::WRONG_PEER));
    let error = refused(&ticket, "b", Side::Source).await;
    assert_eq!(error.code(), Some(code::WRONG_PEER));
    // Signed by another key: this end believes it, the relay does not.
    let forger = ed25519_dalek::SigningKey::from_bytes(&[9; 32]);
    let forged = Verified::check(
        &good.sign(&forger),
        &forger.verifying_key().to_bytes(),
        orbit_bulk::now(),
    )
    .unwrap();
    let error = refused(&forged, "b", Side::Dest).await;
    assert_eq!(error.code(), Some(code::TICKET_INVALID));
    // Expired: checked here at an earlier time than the relay's.
    let mut old = good.clone();
    (old.issued_at, old.expires_at) = (1000, 1060);
    let old = Verified::check(&old.sign(&fleet.hub), &fleet.hub_key(), 1000).unwrap();
    let error = refused(&old, "b", Side::Dest).await;
    assert_eq!(error.code(), Some(code::TICKET_EXPIRED));
}

/// A destination that takes its time holds the source back: only the fixed buffers are ever in flight.
#[tokio::test(flavor = "multi_thread")]
async fn a_slow_destination_holds_the_source_back() {
    let (fleet, dir) = (Fleet::new(), tempfile::tempdir().unwrap());
    let source = Folder::new(&dir.path().join("a"));
    let blocks = 24;
    let stored = stage(&source.0, "export-01", &content(BLOCK * blocks));
    let relay = relay(&fleet).await;
    // The path from the source to the relay counts what the source sent.
    let sent = Arc::new(AtomicU64::new(0));
    let counted = counted(relay, Arc::clone(&sent)).await;
    let mut ticket = fleet.ticket("export-01", &stored);
    ticket.relay_endpoints = vec![relay];
    let ticket = fleet.verified(&ticket);
    wait_at(&fleet, counted, &ticket, source);
    let taken = Arc::new(AtomicU64::new(0));
    let sink = Slow {
        taken: Arc::clone(&taken),
        delay: Duration::from_millis(60),
    };
    let ahead = tokio::spawn({
        let (sent, taken) = (Arc::clone(&sent), Arc::clone(&taken));
        async move {
            let mut most = 0;
            loop {
                let ahead = sent
                    .load(Ordering::SeqCst)
                    .saturating_sub(taken.load(Ordering::SeqCst));
                most = most.max(ahead);
                if taken.load(Ordering::SeqCst) >= (BLOCK * blocks) as u64 {
                    return most;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }
    });
    lane::pull(
        &ticket,
        &node("b"),
        &stored,
        &fleet.identity(&node("b")),
        sink,
    )
    .await
    .unwrap();
    let most = ahead.await.unwrap();
    // Three blocks at the destination, the relay's buffers and the kernel's socket buffers; far from the whole.
    assert!(most < (BLOCK * 14) as u64, "{most} bytes were in flight");
}

async fn counted(to: SocketAddr, sent: Arc<AtomicU64>) -> SocketAddr {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((near, _)) = listener.accept().await {
            let sent = Arc::clone(&sent);
            tokio::spawn(async move {
                let far = tokio::net::TcpStream::connect(to).await.unwrap();
                let (mut far_read, mut far_write) = far.into_split();
                let (mut near_read, mut near_write) = near.into_split();
                let back = async { tokio::io::copy(&mut far_read, &mut near_write).await };
                let forth = async {
                    let mut buffer = vec![0; 64 * 1024];
                    while let Ok(n @ 1..) = near_read.read(&mut buffer).await {
                        far_write.write_all(&buffer[..n]).await?;
                        sent.fetch_add(n as u64, Ordering::SeqCst);
                    }
                    Ok::<_, std::io::Error>(())
                };
                let _ = tokio::join!(back, forth);
            });
        }
    });
    address
}
