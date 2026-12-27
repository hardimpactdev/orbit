//! One live log: reads its source for as long as somebody reads the log, and sends its events as they are due.
use super::{
    Source, StreamSpec, docker, journal, laravel,
    laravel::{LaravelTail, Unavailable},
    limits::{AgentBucket, LineSink, SOURCE_UNAVAILABLE, StreamQueue, agent_bucket},
};
use futures::FutureExt as _;
use orbit_bus_client::client::LogWriter;
use orbit_bus_proto::Refusal;
use std::{sync::Arc, time::Duration};
use tokio::{sync::Semaphore, time::Instant};
use tokio_util::task::AbortOnDropHandle;

/// How often a stream looks for due events; it still sends at most one batch every 250 ms.
const FLUSH_TICK: Duration = Duration::from_millis(50);

/// What the node's live logs share: their number and their rate.
#[derive(Clone, Debug)]
pub struct Streams {
    agent: AgentBucket,
    slots: Arc<Semaphore>,
}

impl Default for Streams {
    fn default() -> Self {
        Self {
            agent: agent_bucket(),
            slots: Arc::new(Semaphore::new(super::MAX_STREAMS)),
        }
    }
}

impl Streams {
    /// Sends the log of `spec` until it ends or its reader leaves, which drops this future and ends the source. An empty
    /// frame comes first and says that the log is open.
    ///
    /// # Errors
    /// The node serves as many logs as it may.
    pub async fn send(&self, spec: StreamSpec, log: &LogWriter) -> Result<(), Refusal> {
        self.send_from(spec, log, read).await
    }

    async fn send_from<F>(
        &self,
        spec: StreamSpec,
        log: &LogWriter,
        read: impl FnOnce(StreamSpec, Arc<StreamQueue>) -> F,
    ) -> Result<(), Refusal>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let _slot = self.slots.try_acquire().map_err(|_| {
            let most = super::MAX_STREAMS;
            Refusal::new(
                "log.limit",
                format!("the node serves {most} live logs already"),
            )
        })?;
        if log.send(bytes::Bytes::new()).await.is_err() {
            return Ok(());
        }
        let queue = Arc::new(StreamQueue::new(spec.id.clone(), Arc::clone(&self.agent)));
        let _reader = AbortOnDropHandle::new(tokio::spawn(read(spec, Arc::clone(&queue))));
        let mut tick = tokio::time::interval(FLUSH_TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let Ok(flush) = queue.flush(Instant::now()) else {
                continue;
            };
            for frame in flush.frames {
                let Ok(body) = serde_json::to_vec(&frame) else {
                    continue;
                };
                // A slow reader slows this down; the queue then drops lines and counts them.
                if log.send(body.into()).await.is_err() {
                    return Ok(());
                }
            }
            if flush.finished {
                return Ok(());
            }
        }
    }
}

/// Reads one source into `queue` until it ends.
async fn read(spec: StreamSpec, queue: Arc<StreamQueue>) {
    let reader = async {
        let mut sink = LineSink::new(Arc::clone(&queue), spec.lines);
        let result = match spec.source {
            Source::Laravel {
                root,
                mount,
                application,
                forbidden,
            } => {
                let tail = LaravelTail::new(&root, &application, forbidden).mounted(mount);
                laravel::run(tail, &mut sink).await
            }
            Source::Journal { unit, guest: None } => journal::run(unit, &mut sink).await,
            Source::Journal {
                unit,
                guest: Some(guest),
            } => journal::run_guest(guest, unit, sink).await,
            Source::Docker {
                container,
                process_id,
            } => docker::run(container, process_id, &mut sink).await,
        };
        if let Err(Unavailable(what)) = result {
            tracing::info!(stream = %spec.id, "log stream ended: {what} unavailable");
            queue.end(SOURCE_UNAVAILABLE);
        }
    };
    if std::panic::AssertUnwindSafe(reader)
        .catch_unwind()
        .await
        .is_err()
    {
        tracing::warn!("log stream reader panicked");
        queue.end(SOURCE_UNAVAILABLE);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use orbit_bus_proto::fleet;
    use serde_json::{Value, json};

    use super::*;
    use crate::test_bus::{Fleet, SOON, within};

    fn spec() -> StreamSpec {
        StreamSpec {
            id: "a".repeat(32),
            lines: 10,
            source: Source::Journal {
                guest: None,
                unit: "orbit-process-1-a.service".into(),
            },
        }
    }

    /// Tells when its source is dropped.
    struct Reading(Arc<AtomicBool>);

    impl Drop for Reading {
        fn drop(&mut self) {
            self.0.store(false, Ordering::SeqCst);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_log_opens_with_an_empty_frame_and_its_reader_leaving_ends_the_source() {
        let fleet = Fleet::new("mini").await;
        let bus = fleet.agent();
        let streams = Streams::default();
        let reading = Arc::new(AtomicBool::new(false));
        let _serving = bus.serve_logs(fleet::LOG, {
            let (streams, reading) = (streams.clone(), Arc::clone(&reading));
            move |request, log| {
                let (streams, reading) = (streams.clone(), Arc::clone(&reading));
                async move {
                    let ends = request == "\"ends\"";
                    let source = move |_, queue: Arc<StreamQueue>| async move {
                        reading.store(true, Ordering::SeqCst);
                        let _reading = Reading(reading);
                        if ends {
                            queue.end(SOURCE_UNAVAILABLE);
                        }
                        std::future::pending::<()>().await;
                    };
                    streams.send_from(spec(), &log, source).await
                }
            }
        });
        let (mut log, first) = fleet.log(&json!("ends")).await.unwrap();
        assert_eq!(first.unwrap(), "");
        let frame = tokio::time::timeout(SOON, log.next()).await.unwrap();
        let frame: Value = serde_json::from_slice(&frame.unwrap().unwrap()).unwrap();
        assert_eq!(frame["event"], "log.ended");
        assert_eq!(frame["data"]["reason"], SOURCE_UNAVAILABLE);
        assert_eq!(log.next().await.unwrap(), None);

        let (log, _) = fleet.log(&json!("stays")).await.unwrap();
        within(|| reading.load(Ordering::SeqCst)).await;
        drop(log);
        within(|| !reading.load(Ordering::SeqCst)).await;

        // One log more than the node serves is refused, and no source is read for it.
        let all = streams.slots.clone();
        within(|| all.available_permits() == super::super::MAX_STREAMS).await;
        let most = u32::try_from(super::super::MAX_STREAMS).unwrap();
        let _held = all.acquire_many(most).await.unwrap();
        let refused = fleet.log(&json!("stays")).await.unwrap_err();
        assert_eq!(refused.code(), Some("log.limit"));
        assert!(!reading.load(Ordering::SeqCst));
    }
}
