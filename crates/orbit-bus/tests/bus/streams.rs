use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use orbit_bus::{Bus, Limits, Quota};
use orbit_bus_client::Client;
use orbit_bus_client::client::{Delivery, Event};
use orbit_bus_proto::{MAX_PAYLOAD, Principal, Refusal, code};

use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::fleet::*;

/// A bus with the Hub and the nodes `a` and `b`.
async fn trio(limits: Limits) -> (Bus, [Client; 3], Fleet) {
    let fleet = Fleet::new();
    let bus = fleet.bus(limits);
    let hub = fleet.connect(&Principal::Hub, all(&bus)).await;
    sync(&hub, &fleet.directory(1, &[node("a"), node("b")])).await;
    let a = fleet.connect(&node("a"), all(&bus)).await;
    let b = fleet.connect(&node("b"), all(&bus)).await;
    (bus, [hub, a, b], fleet)
}

/// Counts how many of its kind exist.
struct Alive(Arc<AtomicU32>);

impl Alive {
    fn new(count: &Arc<AtomicU32>) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(count))
    }
}

impl Drop for Alive {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_ends_with_its_answer_its_time_or_its_cancellation() {
    let (_bus, [hub, a, b], _fleet) = trio(limits()).await;
    let running = Arc::new(AtomicU32::new(0));
    let count = Arc::clone(&running);
    let serving = a
        .serve_calls("a.*", move |request| {
            let alive = Alive::new(&count);
            async move {
                let _alive = alive;
                assert_eq!(request.from, node("b"));
                match request.subject.as_str() {
                    "a.echo" => Ok(request.payload),
                    "a.no" => Err(Refusal::new("app.no", "never")),
                    _ => std::future::pending().await,
                }
            }
        })
        .await
        .unwrap();
    let answers = futures_all((0..20).map(|n| {
        let b = b.clone();
        async move { b.call("a.echo", bytes(&n.to_string()), SOON).await }
    }))
    .await;
    for (n, answer) in answers.into_iter().enumerate() {
        assert_eq!(answer.unwrap(), bytes(&n.to_string()));
    }
    assert_eq!(code_of(b.call("a.no", bytes(""), SOON).await), "app.no");
    assert_eq!(
        code_of(b.call("b.x", bytes(""), SOON).await),
        code::NO_SERVICE
    );
    let none = || running.load(Ordering::SeqCst) == 0;
    eventually("finished calls are gone", async || none()).await;

    let short = Duration::from_millis(100);
    assert_eq!(
        code_of(b.call("a.hang", bytes(""), short).await),
        code::TIMEOUT
    );
    eventually("a late call is cancelled where it runs", async || none()).await;
    let cancel = CancellationToken::new();
    let (caller, token) = (b.clone(), cancel.clone());
    let call = tokio::spawn(async move {
        let limit = Duration::from_secs(7000);
        caller.call_until("a.hang", bytes(""), limit, &token).await
    });
    eventually("the call runs", async || !none()).await;
    cancel.cancel();
    assert_eq!(code_of(call.await.unwrap()), code::CANCELLED);
    eventually("a cancelled call ends where it runs", async || none()).await;

    // The newest client that serves a subject gets its calls.
    let newer = hub
        .serve_calls("a.echo", async |_| Ok(Bytes::from_static(b"hub")))
        .await
        .unwrap();
    let echo = async || b.call("a.echo", bytes("x"), SOON).await;
    assert_eq!(echo().await.unwrap(), bytes("hub"));
    drop(newer);
    eventually("the older one serves again", async || {
        echo().await == Ok(bytes("x"))
    })
    .await;
    drop(serving);
    eventually("nobody serves", async || {
        echo()
            .await
            .is_err_and(|e| e.code() == Some(code::NO_SERVICE))
    })
    .await;
}

async fn futures_all<T: Send + 'static>(
    work: impl Iterator<Item = impl Future<Output = T> + Send + 'static>,
) -> Vec<T> {
    let tasks: Vec<_> = work.map(tokio::spawn).collect();
    let mut done = Vec::new();
    for task in tasks {
        done.push(task.await.unwrap());
    }
    done
}

/// The caller's connection is gone, as when the Hub restarts. The work it asked for goes on, and only the answer is lost.
#[tokio::test(flavor = "multi_thread")]
async fn a_caller_that_goes_away_does_not_stop_the_work() {
    let (bus, [hub, a, b], fleet) = trio(limits()).await;
    let (began, done) = (Notify::new(), Notify::new());
    let state = Arc::new((began, done));
    let shared = Arc::clone(&state);
    let finish = Arc::new(Notify::new());
    let go = Arc::clone(&finish);
    let _serving = a
        .serve_calls("a.build", move |_| {
            let (state, go) = (Arc::clone(&shared), Arc::clone(&go));
            async move {
                state.0.notify_one();
                go.notified().await;
                state.1.notify_one();
                Ok(Bytes::new())
            }
        })
        .await
        .unwrap();
    let before = connected(&a).await;
    // The Hub goes away with its connection, and the node b drops only the call.
    for caller in [hub, b.clone()] {
        let asking = caller.clone();
        let limit = Duration::from_secs(7200);
        let call = tokio::spawn(async move { asking.call("a.build", bytes(""), limit).await });
        tokio::time::timeout(SOON, state.0.notified())
            .await
            .unwrap();
        if connected(&caller).await.principal == Principal::Hub {
            caller.close().await;
            call.await.unwrap().unwrap_err();
        } else {
            call.abort();
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        finish.notify_one();
        let ended = tokio::time::timeout(SOON, state.1.notified()).await;
        assert!(ended.is_ok(), "the work ended with its caller");
    }
    assert_eq!(connected(&a).await, before);
    // Nothing of either call is left at the bus.
    let hub = fleet.connect(&Principal::Hub, all(&bus)).await;
    assert_eq!(hub.inspect().await.unwrap().streams, 1);
}

/// The largest message goes through whole, as a call, its answer and a notice. The next larger one goes nowhere.
#[tokio::test(flavor = "multi_thread")]
async fn a_whole_state_fits_one_message() {
    let (_bus, [hub, a, b], _fleet) = trio(limits()).await;
    let _echo = a
        .serve_calls("a.echo", async |request| Ok(request.payload))
        .await
        .unwrap();
    let mut state = b.subscribe("a.state").await.unwrap();
    let large = Bytes::from(vec![7; MAX_PAYLOAD]);
    assert_eq!(
        hub.call("a.echo", large.clone(), SOON).await.unwrap(),
        large
    );
    a.publish("a.state", large.clone()).await.unwrap();
    let Event::Item(Delivery::Message { payload, .. }) = state.next().await.unwrap() else {
        panic!("no message");
    };
    assert_eq!(payload, large);
    let over = Bytes::from(vec![7; MAX_PAYLOAD + 1]);
    assert!(hub.call("a.echo", over, SOON).await.is_err());
    assert_eq!(
        hub.call("a.echo", bytes("x"), SOON).await.unwrap(),
        bytes("x")
    );
}

/// A reader that does not read stops the source within the connections' windows, and one that leaves ends it.
#[tokio::test(flavor = "multi_thread")]
async fn a_log_waits_for_its_reader_and_ends_with_it() {
    let (_bus, [hub, a, b], _fleet) = trio(limits()).await;
    let (sent, running) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    let (count, alive) = (Arc::clone(&sent), Arc::clone(&running));
    let _log = a
        .serve_logs("a.log", move |request, log| {
            let (count, alive) = (Arc::clone(&count), Alive::new(&alive));
            async move {
                let _alive = alive;
                if request.payload.as_ref() == b"short" {
                    log.send(bytes("only")).await.ok();
                    return Err(Refusal::new("app.gone", "the file is gone"));
                }
                let chunk = Bytes::from(vec![7; 64 * 1024]);
                while log.send(chunk.clone()).await.is_ok() {
                    count.fetch_add(1, Ordering::SeqCst);
                }
                Ok(())
            }
        })
        .await
        .unwrap();
    let mut short = b.open_log("a.log", bytes("short")).await.unwrap();
    assert_eq!(short.next().await.unwrap(), Some(bytes("only")));
    assert_eq!(code_of(short.next().await), "app.gone");

    let mut log = b.open_log("a.log", bytes("")).await.unwrap();
    assert_eq!(log.next().await.unwrap().unwrap().len(), 64 * 1024);
    // It goes on until everything on the way is full, and then stands still.
    let settled = async || {
        let mut last = 0;
        loop {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let now = sent.load(Ordering::SeqCst);
            if now == last {
                return now;
            }
            last = now;
        }
    };
    let stood = settled().await;
    assert!(
        stood < 100,
        "{stood} chunks of 64 KiB were taken for nobody"
    );
    // The rest of the node's connection is not held up.
    let _echo = a
        .serve_calls("a.echo", async |request| Ok(request.payload))
        .await
        .unwrap();
    let answer = b.call("a.echo", bytes("on"), SOON).await;
    assert_eq!(answer.unwrap(), bytes("on"));
    for _ in 0..200 {
        assert_eq!(log.next().await.unwrap().unwrap().len(), 64 * 1024);
    }
    assert!(sent.load(Ordering::SeqCst) > stood);

    let left = Instant::now();
    drop(log);
    eventually("the source ends", async || {
        running.load(Ordering::SeqCst) == 0
    })
    .await;
    assert!(
        left.elapsed() < Duration::from_secs(1),
        "{:?}",
        left.elapsed()
    );
    eventually("the bus forgets it", async || {
        hub.inspect().await.unwrap().streams == 2
    })
    .await;
}

/// One node floods the bus with everything it can. It runs into its own limits, and its sibling notices nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_flood_reaches_its_own_limits_and_nobody_elses() {
    let limits = Limits {
        quota: Quota {
            streams: 16,
            subscriptions: 4,
            waiting_bytes: 4 << 20,
            request_bytes: 1 << 20,
            ..Quota::CLIENT
        },
        hub_quota: Quota {
            waiting_bytes: 4 << 20,
            ..Quota::HUB
        },
        ..limits()
    };
    let (_bus, [hub, noisy, calm], _fleet) = trio(limits).await;
    let _serving = hub
        .serve_calls("hub.*", async |request| match request.subject.as_str() {
            "hub.hang" => std::future::pending().await,
            _ => Ok(request.payload),
        })
        .await
        .unwrap();
    // The Hub does not read this subscription, so what the flood publishes stays queued.
    let mut unread = hub.subscribe("event.>").await.unwrap();

    let mut feeds = Vec::new();
    let over = loop {
        match noisy.subscribe("x").await {
            Ok(feed) => feeds.push(feed),
            Err(error) => break error,
        }
    };
    assert_eq!((feeds.len(), over.code()), (4, Some(code::QUOTA)));
    drop(feeds);
    // A request the node has no room for is refused before it is read.
    let large = Bytes::from(vec![1; (1 << 20) + 1]);
    let refusal = noisy.call("hub.echo", large.clone(), SOON).await;
    assert_eq!(code_of(refusal), code::QUOTA);

    let publisher = noisy.clone();
    let flood = tokio::spawn(async move {
        loop {
            let _ = publisher
                .publish("event.noise", large.slice(..64 * 1024))
                .await;
        }
    });
    let calls: Vec<_> = (0..40)
        .map(|_| {
            let noisy = noisy.clone();
            tokio::spawn(async move { noisy.call("hub.hang", bytes(""), SOON).await })
        })
        .collect();
    eventually("the flood meets its limits", async || {
        let counters = hub.inspect().await.unwrap().counters;
        counters.missed > 100 && counters.quota_refused >= 40 - 16
    })
    .await;

    let mut slowest = Duration::ZERO;
    for n in 0..100 {
        let began = Instant::now();
        let payload = bytes(&n.to_string());
        let answer = calm.call("hub.echo", payload.clone(), SOON).await;
        assert_eq!(answer.unwrap(), payload);
        slowest = slowest.max(began.elapsed());
    }
    assert!(slowest < Duration::from_secs(1), "{slowest:?}");
    calm.publish("event.calm", bytes("here")).await.unwrap();
    flood.abort();
    for call in calls {
        call.abort();
    }
    // The sibling's message is in the Hub's queue: the flood could not fill it.
    let calm_came = async {
        loop {
            if let Event::Item(Delivery::Message { subject, .. }) = unread.next().await.unwrap()
                && subject == "event.calm"
            {
                return;
            }
        }
    };
    tokio::time::timeout(SOON, calm_came).await.unwrap();
}
