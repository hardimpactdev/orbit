use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use orbit_bus::{Bus, Limits, Quota};
use orbit_bus_client::client::{Delivery, Document, Event};
use orbit_bus_client::{Client, Error};
use orbit_bus_proto::stream::Generation;
use orbit_bus_proto::{Principal, Refusal, Transport, code};

use crate::fleet::*;

/// A bus with the Hub and the nodes `a` and `b`, the nodes over `transport`.
async fn trio(
    limits: Limits,
    transport: Transport,
) -> (tempfile::TempDir, Bus, [Client; 3], Fleet) {
    let (fleet, dir) = (Fleet::new(), tempfile::tempdir().unwrap());
    let bus = fleet.bus(dir.path(), limits).await;
    let hub = fleet.connect(&Principal::Hub, all(&bus)).await;
    sync(&hub, &fleet.directory(1, &[node("a"), node("b")])).await;
    let a = fleet.connect(&node("a"), over(&bus, transport)).await;
    let b = fleet.connect(&node("b"), over(&bus, transport)).await;
    (dir, bus, [hub, a, b], fleet)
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
async fn a_call_ends_with_its_answer_its_time_or_its_caller() {
    for transport in BOTH {
        let (_dir, _bus, [hub, a, b], _fleet) = trio(limits(), transport).await;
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
        let caller = b.clone();
        let call = tokio::spawn(async move { caller.call("a.hang", bytes(""), SOON).await });
        eventually("the call runs", async || !none()).await;
        call.abort();
        eventually("a left call is cancelled where it runs", async || none()).await;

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

/// A reader that does not read stops the source within the connections' windows, and one that leaves ends it.
#[tokio::test(flavor = "multi_thread")]
async fn a_log_waits_for_its_reader_and_ends_with_it() {
    for transport in BOTH {
        let (_dir, _bus, [hub, a, b], _fleet) = trio(limits(), transport).await;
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
        let answer = hub.get_retained("a.none").await.unwrap();
        assert_eq!(
            answer,
            Document::Absent {
                key: "a.none".into()
            }
        );
        b.put_retained("b.state", Generation::new(1, 1), bytes("on"))
            .await
            .unwrap();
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
            hub.inspect().await.unwrap().streams == 1
        })
        .await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_retained_document_takes_no_write_of_an_earlier_writer() {
    let (_dir, _bus, [hub, a, b], fleet) = trio(limits(), Transport::Quic).await;
    let key = "state.a";
    let put = async |epoch, writer, text: &str| {
        a.put_retained(key, Generation::new(epoch, writer), bytes(text))
            .await
    };
    let read = async || match b.get_retained(key).await.unwrap() {
        Document::Value { payload, .. } => Some(payload),
        Document::Absent { .. } => None,
    };
    let fenced = |epoch, writer| Err(Error::Fenced(Generation::new(epoch, writer)));
    put(1, 5, "five").await.unwrap();
    // One writer writes often.
    put(1, 5, "five again").await.unwrap();
    assert_eq!(put(1, 4, "late").await, fenced(1, 5));
    assert_eq!(put(0, 9, "older epoch").await, fenced(1, 5));
    assert_eq!(read().await, Some(bytes("five again")));

    let mut watch = b.watch_retained("state.*").await.unwrap();
    let value = |writer, text: &str| {
        Event::Item(Document::Value {
            key: key.into(),
            generation: Generation::new(1, writer),
            payload: bytes(text),
        })
    };
    assert_eq!(watch.next().await.unwrap(), value(5, "five again"));
    assert_eq!(watch.next().await.unwrap(), Event::Current);
    put(1, 6, "six").await.unwrap();
    assert_eq!(watch.next().await.unwrap(), value(6, "six"));
    let early = a.delete_retained(key, Generation::new(1, 5)).await;
    assert_eq!(early, fenced(1, 6));
    a.delete_retained(key, Generation::new(1, 7)).await.unwrap();
    let gone = Event::Item(Document::Absent { key: key.into() });
    assert_eq!(watch.next().await.unwrap(), gone);
    // Removed is removed, also for a write that was on its way.
    assert_eq!(put(1, 6, "late").await, fenced(1, 7));
    assert_eq!(read().await, None);

    // A new epoch of the directory fences every writer of the old one, also of documents nobody wrote yet.
    let mut directory = fleet.directory(1, &[node("a"), node("b")]);
    directory.fleet_epoch = 2;
    sync(&hub, &directory).await;
    assert_eq!(put(1, 99, "old epoch").await, fenced(2, 0));
    put(2, 0, "new epoch").await.unwrap();
    assert_eq!(read().await, Some(bytes("new epoch")));
    let report = hub.inspect().await.unwrap();
    assert_eq!((report.documents, report.counters.fenced), (1, 5));
}

/// The epoch is the directory's: nobody makes a document that no later writer can replace. And removing a document gives
/// its room back.
#[tokio::test(flavor = "multi_thread")]
async fn a_writer_can_neither_run_ahead_of_the_epoch_nor_run_out_of_removals() {
    let mut limits = limits();
    limits.quota.documents = 4;
    let (_dir, _bus, [hub, a, _b], _fleet) = trio(limits, Transport::Quic).await;
    let far = Generation::new(u64::MAX, u64::MAX);
    for writer in [&a, &hub] {
        let put = writer.put_retained("a.x", far, bytes("mine")).await;
        assert_eq!(code_of(put), code::PROTOCOL);
        assert_eq!(
            code_of(writer.delete_retained("a.x", far).await),
            code::PROTOCOL
        );
    }
    let generation = Generation::new(1, 1);
    for n in 0..20 {
        let key = format!("a.{n}");
        a.put_retained(&key, generation, bytes("on")).await.unwrap();
        a.delete_retained(&key, generation).await.unwrap();
    }
    let late = a.put_retained("a.0", Generation::new(1, 0), bytes("late"));
    assert_eq!(late.await, Err(Error::Fenced(generation)));
    for n in 0..4 {
        let key = format!("a.{n}");
        a.put_retained(&key, generation, bytes("on")).await.unwrap();
    }
    let fifth = a.put_retained("a.4", generation, bytes("on")).await;
    assert_eq!(code_of(fifth), code::QUOTA);
    assert_eq!(hub.inspect().await.unwrap().documents, 4);
}

/// One node floods the bus with everything it can. It runs into its own limits, and its sibling notices nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_flood_reaches_its_own_limits_and_nobody_elses() {
    let limits = Limits {
        quota: Quota {
            streams: 16,
            subscriptions: 4,
            waiting_bytes: 4 << 20,
            documents: 8,
            document_bytes: 1 << 20,
            ..Quota::CLIENT
        },
        hub_quota: Quota {
            waiting_bytes: 4 << 20,
            ..Quota::HUB
        },
        ..limits()
    };
    for transport in BOTH {
        let (_dir, _bus, [hub, noisy, calm], _fleet) = trio(limits, transport).await;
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
        let generation = Generation::new(1, 1);
        for n in 0..8 {
            let key = format!("doc.{n}");
            noisy
                .put_retained(&key, generation, bytes("d"))
                .await
                .unwrap();
        }
        let more = noisy.put_retained("doc.8", generation, bytes("d")).await;
        assert_eq!(code_of(more), code::QUOTA);
        let large = Bytes::from(vec![1; 1 << 20]);
        let more = noisy.put_retained("doc.0", generation, large.clone()).await;
        assert_eq!(code_of(more), code::QUOTA);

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
        calm.put_retained("calm", generation, bytes("d"))
            .await
            .unwrap();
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
}
