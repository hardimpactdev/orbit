//! What the Hub counts on its link to the message bus, in memory and without a lock. Nothing of it is written to the records.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Duration;

use orbit_bus_client::Error;
use orbit_bus_proto::code;
use orbit_extension::{
    BUS_CALL_BOUNDS, BusCallCounts, BusCallDurationHistogram, BusHubMetrics, counters::BOUNDS,
};
use tokio::time::Instant;

/// The counts of one [`Link`](super::Link).
#[derive(Debug, Default)]
pub(super) struct Telemetry {
    connections: AtomicU64,
    in_flight: AtomicU64,
    ok: AtomicU64,
    timeout: AtomicU64,
    refused: AtomicU64,
    lost: AtomicU64,
    frame: AtomicU64,
    cancelled: AtomicU64,
    /// Completed calls by the first bound they fit, and then the longer ones. Each counts in one bucket only.
    buckets: [AtomicU64; BOUNDS + 1],
    /// The time the completed calls took. It lasts for half a million years of calls.
    sum_micros: AtomicU64,
}

impl Telemetry {
    /// The Hub got a connection to the bus.
    pub(super) fn connected(&self) {
        self.connections.fetch_add(1, Relaxed);
    }

    /// Counts a call that begins. It is open until the caller says how it ended, or drops it.
    pub(super) fn call(&self) -> OpenCall<'_> {
        self.in_flight.fetch_add(1, Relaxed);
        OpenCall {
            telemetry: self,
            began: Instant::now(),
            completed: false,
        }
    }

    fn observe(&self, took: Duration) {
        let fits = |bound: &u32| took <= Duration::from_millis(u64::from(*bound));
        let bucket = BUS_CALL_BOUNDS.iter().position(fits).unwrap_or(BOUNDS);
        self.buckets[bucket].fetch_add(1, Relaxed);
        let micros = u64::try_from(took.as_micros()).unwrap_or(u64::MAX);
        self.sum_micros.fetch_add(micros, Relaxed);
    }

    /// Every count, beside whether the Hub is `connected`.
    pub(super) fn read(&self, connected: bool) -> BusHubMetrics {
        let mut count = 0;
        let cumulative = self.buckets.each_ref().map(|bucket| {
            count += bucket.load(Relaxed);
            count
        });
        BusHubMetrics {
            connected,
            connections_total: self.connections.load(Relaxed),
            in_flight_calls: self.in_flight.load(Relaxed),
            calls: BusCallCounts {
                ok: self.ok.load(Relaxed),
                timeout: self.timeout.load(Relaxed),
                refused: self.refused.load(Relaxed),
                lost: self.lost.load(Relaxed),
                frame: self.frame.load(Relaxed),
                cancelled: self.cancelled.load(Relaxed),
            },
            call_durations: BusCallDurationHistogram {
                cumulative,
                sum: Duration::from_micros(self.sum_micros.load(Relaxed)),
                count,
            },
        }
    }
}

/// A call that is open. Dropped before it completed, it counts as cancelled.
pub(super) struct OpenCall<'a> {
    telemetry: &'a Telemetry,
    began: Instant,
    completed: bool,
}

impl OpenCall<'_> {
    /// The call ended with `result`.
    pub(super) fn completed<T>(mut self, result: &Result<T, Error>) {
        let telemetry = self.telemetry;
        let outcome = match result {
            Ok(_) => &telemetry.ok,
            Err(Error::Refused(refusal)) if refusal.code == code::TIMEOUT => &telemetry.timeout,
            Err(Error::Refused(_)) => &telemetry.refused,
            Err(Error::Lost(_)) => &telemetry.lost,
            Err(Error::Frame(_)) => &telemetry.frame,
        };
        outcome.fetch_add(1, Relaxed);
        telemetry.observe(self.began.elapsed());
        self.completed = true;
    }
}

impl Drop for OpenCall<'_> {
    fn drop(&mut self) {
        if !self.completed {
            self.telemetry.cancelled.fetch_add(1, Relaxed);
        }
        self.telemetry.in_flight.fetch_sub(1, Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::body::Bytes;
    use laravel::Application;
    use orbit_bus_client::{Client, client::Serving};
    use orbit_bus_proto::{MAX_PAYLOAD, Refusal, fleet};
    use orbit_extension::BusMetrics;
    use tokio::sync::Notify;

    use super::*;
    use crate::live_bus::{LiveBus, eventually, identity};
    use crate::{
        AppState,
        bus_link::{RETRY, usable},
        db,
    };

    const LIMIT: Duration = Duration::from_secs(15);

    /// A node on `bus`, the subject where it answers the Hub, and what tells that it got a call it never answers.
    async fn served(bus: &LiveBus, state: &AppState) -> (Client, Serving, String, Arc<Notify>) {
        let now = chrono::Utc::now();
        db::insert_node("n", "n", &[], now).await.unwrap();
        let address = Some("10.44.0.31");
        db::access::set_address("n", address).await.unwrap();
        let agent = bus.join(state, "n").await;
        let subject = fleet::to_node(&identity("n").await, fleet::RPC);
        let hangs = Arc::new(Notify::new());
        let got = Arc::clone(&hangs);
        let serving = agent.serve_calls(&subject, move |request| {
            let got = Arc::clone(&got);
            async move {
                match &request.payload[..] {
                    b"hangs" => {
                        got.notify_one();
                        std::future::pending().await
                    }
                    b"refused" => Err(Refusal::new("synthetic.refusal", "no")),
                    _ => Ok(Bytes::from_static(b"answer")),
                }
            }
        });
        let serving = serving.await.unwrap();
        (agent, serving, subject, hangs)
    }

    async fn metrics(state: &AppState) -> BusMetrics {
        state.bus_link.metrics(LIMIT).await
    }

    /// Each completed call counts once by how it ended, and its time in the histogram.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_completed_call_counts_by_its_outcome_and_time(app: Application) {
        let state: AppState = (*crate::testing::state(&app).await).clone();
        let mut bus = LiveBus::serving(&state).await;
        let (_agent, _serving, subject, _) = served(&bus, &state).await;
        let link = &state.bus_link;
        let before = metrics(&state).await.hub;
        assert_eq!(before.calls, BusCallCounts::default());
        assert_eq!(before.call_durations, BusCallDurationHistogram::default());

        link.call(&subject, "ask".into(), LIMIT).await.unwrap();
        let refused = link.call(&subject, "refused".into(), LIMIT).await;
        assert_eq!(refused.unwrap_err().code(), Some("synthetic.refusal"));
        let nobody = link.call("node.none.rpc", Bytes::new(), LIMIT).await;
        assert!(matches!(nobody, Err(Error::Refused(_))), "{nobody:?}");
        let large = Bytes::from(vec![0; MAX_PAYLOAD + 1]);
        let large = link.call(&subject, large, LIMIT).await;
        assert!(matches!(large, Err(Error::Frame(_))), "{large:?}");
        // Longer than the bound of 250 milliseconds.
        let limit = Duration::from_millis(300);
        let late = link.call(&subject, "hangs".into(), limit).await;
        assert_eq!(late.unwrap_err().code(), Some(code::TIMEOUT));
        bus.stop().await;
        eventually(async || !link.connected()).await;
        let lost = link.call(&subject, "ask".into(), LIMIT).await;
        assert!(matches!(lost, Err(Error::Lost(_))), "{lost:?}");

        let after = metrics(&state).await.hub;
        let expected = BusCallCounts {
            ok: 1,
            timeout: 1,
            refused: 2,
            lost: 1,
            frame: 1,
            cancelled: 0,
        };
        assert_eq!(after.calls, expected);
        assert_eq!(after.in_flight_calls, 0);
        let durations = after.call_durations;
        assert_eq!((durations.count, durations.cumulative[BOUNDS]), (6, 6));
        assert!(durations.cumulative.is_sorted());
        let quarter = BUS_CALL_BOUNDS.iter().position(|bound| *bound == 250);
        assert!(durations.cumulative[quarter.unwrap()] <= 5);
        assert!(durations.sum >= limit, "{:?}", durations.sum);
    }

    /// A call that its caller drops is open no more. It counts as cancelled, and its time nowhere.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_dropped_call_is_cancelled_and_no_longer_in_flight(app: Application) {
        let state: AppState = (*crate::testing::state(&app).await).clone();
        let bus = LiveBus::serving(&state).await;
        let (_agent, _serving, subject, hangs) = served(&bus, &state).await;
        {
            let mut call = Box::pin(state.bus_link.call(&subject, "hangs".into(), LIMIT));
            tokio::select! {
                answer = &mut call => panic!("it ended: {answer:?}"),
                () = hangs.notified() => {}
            }
            let open = metrics(&state).await.hub;
            assert_eq!((open.in_flight_calls, open.calls.cancelled), (1, 0));
        }
        let hub = metrics(&state).await.hub;
        assert_eq!(hub.in_flight_calls, 0);
        let expected = BusCallCounts {
            cancelled: 1,
            ..BusCallCounts::default()
        };
        assert_eq!(hub.calls, expected);
        assert_eq!(hub.call_durations, BusCallDurationHistogram::default());
    }

    /// Each connection counts once, however often the Hub has to give the bus its list over it. Without one there is no report.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_connection_counts_once_and_a_stopped_bus_has_no_report(app: Application) {
        let state: AppState = (*crate::testing::state(&app).await).clone();
        let nothing = metrics(&state).await;
        assert_eq!((nothing.hub.connected, nothing.broker), (false, None));
        assert_eq!(nothing.hub.connections_total, 0);

        let mut bus = LiveBus::serving(&state).await;
        assert_eq!(metrics(&state).await.hub.connections_total, 1);
        bus.stop().await;
        eventually(async || !state.bus_link.connected()).await;
        let away = metrics(&state).await;
        assert_eq!((away.hub.connected, away.broker), (false, None));
        assert_eq!(away.hub.connections_total, 1);

        // The Hub cannot sign the list, and tries again and again over the same connection.
        let rename = async |from: &str, to: &str| {
            let statement = format!("ALTER TABLE {from} RENAME TO {to}");
            let query = laravel::db::default_connection().unwrap();
            let query = query.query(laravel::db::AssertSqlSafe(statement));
            query.statement().await.unwrap();
        };
        rename("hub_signing_key", "away").await;
        bus.start().await;
        eventually(async || state.bus_link.connected()).await;
        tokio::time::sleep(RETRY * 5).await;
        assert_eq!(usable(&state).await, None, "the bus has no list");
        assert_eq!(metrics(&state).await.hub.connections_total, 2);
        rename("away", "hub_signing_key").await;
        eventually(async || usable(&state).await.is_some()).await;
        assert_eq!(metrics(&state).await.hub.connections_total, 2);
    }

    /// Whoever reads the metrics gets the bus's own state of now or none, and changes nothing that the Hub counts of its calls.
    #[laravel::test(app = crate::testing::testing)]
    async fn reading_the_metrics_counts_no_call_also_when_the_bus_is_silent(app: Application) {
        let state: AppState = (*crate::testing::state(&app).await).clone();
        let bus = LiveBus::serving(&state).await;
        let (_agent, _serving, subject, _) = served(&bus, &state).await;
        let answer = state.bus_link.call(&subject, "ask".into(), LIMIT).await;
        answer.unwrap();

        let first = metrics(&state).await;
        assert!(first.hub.connected);
        assert_eq!((first.hub.calls.ok, first.hub.call_durations.count), (1, 1));
        let report = first.broker.expect("the bus tells its state");
        assert_eq!(report.nodes_online, [identity("n").await]);

        bus.reachable(false);
        let began = Instant::now();
        let silent = state.bus_link.metrics(Duration::from_millis(50)).await;
        assert!(began.elapsed() < Duration::from_secs(1), "it held up");
        assert_eq!(silent.broker, None);
        assert_eq!(
            silent.hub, first.hub,
            "still connected, and nothing counted"
        );
    }

    /// A call counts up to each bound that it does not exceed, by its exact time, and one over every bound in the last count only.
    #[test]
    fn a_call_counts_in_every_bucket_it_fits() {
        let telemetry = Telemetry::default();
        for micros in [1000, 1001, 30_000_000, 30_000_001] {
            telemetry.observe(Duration::from_micros(micros));
        }
        let durations = telemetry.read(false).call_durations;
        assert_eq!(
            durations.cumulative,
            [1, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 3, 4]
        );
        assert_eq!(durations.count, 4);
        assert_eq!(durations.sum, Duration::from_micros(60_002_002));
    }
}
