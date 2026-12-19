//! The Swift client against the in-process stand-in for Vault's service (`fixture`).
#![cfg(target_os = "macos")]
#![expect(clippy::unwrap_used, reason = "test setup")]

use std::time::{Duration, Instant};

use conn_vault_xpc::fixture::{Fixture, Mode, Pinned, Stats};
use conn_vault_xpc::{Error, MAX_FRAME};

fn fixture(mode: Mode) -> Fixture {
    Fixture::start(mode).unwrap()
}

/// Waits until `done(stats)` holds, for at most five seconds.
async fn until(fixture: &Fixture, done: impl Fn(&Stats) -> bool) -> Stats {
    let start = Instant::now();
    loop {
        let stats = fixture.stats();
        if done(&stats) {
            return stats;
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "fixture never reached the expected state: {stats:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Every call through `fixture` settled exactly once: `calls` settlements, none outstanding.
async fn all_settled(fixture: &Fixture, calls: i64) -> Stats {
    let stats = until(fixture, |s| {
        s.settled_calls >= calls && s.unsettled_calls == 0
    })
    .await;
    assert_eq!(stats.settled_calls, calls, "each call settles exactly once");
    stats
}

const REQUEST: &[u8] = br#"{"version":1,"id":"A","kind":"status"}"#;

#[tokio::test]
async fn discovery_challenge_and_one_reply_frame() {
    let vault = fixture(Mode::Echo(Duration::ZERO));
    let reply = vault.client().exchange(REQUEST).await;
    assert_eq!(
        reply.as_deref(),
        Ok(REQUEST),
        "the reply frame comes back whole"
    );
    let stats = all_settled(&vault, 1).await;
    assert_eq!(stats.discoveries, 1, "one discovery query per call");
    assert_eq!(stats.frames, 1, "one request frame per session");
    assert_eq!(
        stats.challenges_answered, 1,
        "the audit challenge is answered"
    );
    until(&vault, |s| s.sessions_ended == 1).await;
}

#[tokio::test]
async fn each_call_opens_a_fresh_session() {
    let vault = fixture(Mode::Echo(Duration::ZERO));
    let client = vault.client();
    for _ in 0..3 {
        assert_eq!(
            client.exchange(REQUEST).await.as_deref(),
            Ok(REQUEST),
            "reply"
        );
    }
    let stats = all_settled(&vault, 3).await;
    assert_eq!(
        (stats.discoveries, stats.frames),
        (3, 3),
        "one discovery and session each"
    );
    until(&vault, |s| s.sessions_ended == 3).await;
}

#[tokio::test]
async fn a_missing_endpoint_is_unavailable() {
    let vault = fixture(Mode::NoEndpoint);
    assert_eq!(
        vault.client().exchange(REQUEST).await,
        Err(Error::Unavailable),
        "no endpoint"
    );
    let stats = all_settled(&vault, 1).await;
    assert_eq!(stats.frames, 0, "nothing reaches an endpoint");
}

#[tokio::test]
async fn a_discovery_peer_that_is_not_vault_is_rejected() {
    let vault = fixture(Mode::Echo(Duration::ZERO));
    let client = vault.client_pinning(Pinned::Discovery);
    assert_eq!(
        client.exchange(REQUEST).await,
        Err(Error::Unavailable),
        "untrusted directory"
    );
    let stats = all_settled(&vault, 1).await;
    assert_eq!(stats.frames, 0, "no frame leaves for an untrusted peer");
}

#[tokio::test]
async fn an_endpoint_peer_that_is_not_vault_is_rejected() {
    let vault = fixture(Mode::Echo(Duration::ZERO));
    let client = vault.client_pinning(Pinned::Endpoint);
    // XPC checks the peer on the first message it sends back, so the one-way request (which
    // carries no secret) is delivered, but the peer's challenge is never seen or answered and the
    // session ends. Swift exposes no structured reason, so this reads like any session that ended
    // before Vault's challenge. The pinned discovery session is what hands out only Vault's
    // endpoint.
    assert_eq!(
        client.exchange(REQUEST).await,
        Err(Error::Refused),
        "untrusted endpoint"
    );
    let stats = all_settled(&vault, 1).await;
    assert_eq!(
        stats.challenges_answered, 0,
        "no challenge is answered for an untrusted peer"
    );
    until(&vault, |s| s.sessions_ended == 1).await;
}

#[tokio::test]
async fn a_refusal_before_the_challenge_is_refused() {
    let vault = fixture(Mode::Refuse);
    assert_eq!(
        vault.client().exchange(REQUEST).await,
        Err(Error::Refused),
        "refused"
    );
    let stats = all_settled(&vault, 1).await;
    assert_eq!(stats.challenges_answered, 0, "no challenge was sent");
}

#[tokio::test]
async fn a_disconnect_after_the_challenge_is_interrupted() {
    let vault = fixture(Mode::DropAfterChallenge);
    assert_eq!(
        vault.client().exchange(REQUEST).await,
        Err(Error::Interrupted),
        "dropped"
    );
    all_settled(&vault, 1).await;
}

#[tokio::test]
async fn a_reply_without_the_challenge_is_not_accepted() {
    let vault = fixture(Mode::SkipChallenge);
    assert_eq!(
        vault.client().exchange(REQUEST).await,
        Err(Error::Interrupted),
        "no challenge"
    );
    all_settled(&vault, 1).await;
}

#[tokio::test]
async fn replies_over_64_kib_are_refused() {
    let vault = fixture(Mode::Oversized);
    assert_eq!(
        vault.client().exchange(REQUEST).await,
        Err(Error::Interrupted),
        "oversized reply"
    );
    all_settled(&vault, 1).await;
}

#[tokio::test]
async fn requests_are_bounded_to_64_kib() {
    let vault = fixture(Mode::Echo(Duration::ZERO));
    let client = vault.client();
    let largest = vec![b' '; MAX_FRAME];
    assert_eq!(
        client.exchange(&largest).await,
        Ok(largest.clone()),
        "exactly 64 KiB passes"
    );
    let too_large = vec![b' '; MAX_FRAME + 1];
    assert_eq!(
        client.exchange(&too_large).await,
        Err(Error::Interrupted),
        "64 KiB + 1"
    );
    assert_eq!(
        client.exchange(b"").await,
        Err(Error::Interrupted),
        "empty request"
    );
    let stats = all_settled(&vault, 3).await;
    assert_eq!(
        stats.discoveries, 1,
        "rejected requests never leave this process"
    );
}

#[tokio::test]
async fn dropping_an_exchange_cancels_it_and_settles_once() {
    let vault = fixture(Mode::Hang);
    let exchange = vault.client().exchange(REQUEST);
    let pending = tokio::spawn(exchange);
    until(&vault, |s| s.challenges_answered == 1).await;
    pending.abort();
    assert!(
        pending.await.unwrap_err().is_cancelled(),
        "the exchange was dropped"
    );
    let stats = all_settled(&vault, 1).await;
    until(&vault, |s| s.sessions_ended == 1 && s.active == 0).await;
    assert_eq!(stats.frames, 1, "one request");
}

#[tokio::test]
async fn a_timeout_cancels_the_session() {
    let vault = fixture(Mode::Hang);
    let outcome =
        tokio::time::timeout(Duration::from_millis(300), vault.client().exchange(REQUEST)).await;
    assert!(outcome.is_err(), "Vault never answers");
    all_settled(&vault, 1).await;
    until(&vault, |s| s.sessions_ended == 1 && s.active == 0).await;
}

#[tokio::test]
async fn dropping_before_discovery_answers_settles_once() {
    let vault = fixture(Mode::Echo(Duration::ZERO));
    drop(vault.client().exchange(REQUEST));
    all_settled(&vault, 1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_exchanges_each_get_their_own_reply() {
    let vault = fixture(Mode::Echo(Duration::from_millis(300)));
    let calls: Vec<_> = (0..8)
        .map(|n| {
            let payload = format!(r#"{{"version":1,"id":"{n}"}}"#).into_bytes();
            let exchange = vault.client().exchange(&payload);
            tokio::spawn(async move { (payload, exchange.await) })
        })
        .collect();
    for call in calls {
        let (payload, reply) = call.await.unwrap();
        assert_eq!(reply, Ok(payload), "each session carries its own reply");
    }
    let stats = all_settled(&vault, 8).await;
    assert!(
        stats.max_active > 1,
        "the exchanges ran side by side: {stats:?}"
    );
}
