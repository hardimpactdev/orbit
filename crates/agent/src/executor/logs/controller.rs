//! Starts and stops log streams to match the Hub's list, and publishes their events on NATS. Over the message bus each log has a
//! stream of its own ([`Hub::open`]).
//!
//! Ported from the old Orbit agent's `apps/agent/src/logs/controller.rs` (ADR 0153): the same reconcile, the same
//! re-sent end for a stream the list still names, and the same fail-closed stop after 60 seconds without a list. The
//! list now arrives in a `log.streams_apply` action instead of an HTTPS fetch, and events go to
//! `<prefix>.logs.<node>.<stream>` instead of a Reverb channel. Orbit ended the whole agent when a reader panicked
//! (its observer's supervisor restarted it); here a reader that panics only ends its stream with
//! `source_unavailable`.
use super::{
    MAX_STREAMS, Source, StreamSpec, docker,
    events::Frame,
    journal, laravel,
    laravel::{LaravelTail, Unavailable},
    limits::{
        AgentBucket, LIST_UNAVAILABLE, LineSink, SOURCE_UNAVAILABLE, StreamQueue, agent_bucket,
    },
};
use futures::FutureExt as _;
use orbit_agent::hub_calls::{LOG_LIMIT, Log};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot},
    task::JoinHandle,
    time::Instant,
};
use tokio_util::task::AbortOnDropHandle;

/// Without a list for this long, every stream stops.
pub const FAIL_CLOSED: Duration = Duration::from_secs(60);
/// How often the publisher looks for due batches; each stream still sends at most one every 250 ms.
const FLUSH_TICK: Duration = Duration::from_millis(50);

#[derive(Debug, Default)]
struct Registry {
    streams: BTreeMap<String, Arc<StreamQueue>>,
    /// Streams whose end was sent, with its reason. They are not started again while the list still names them; the
    /// end is sent again instead, in case it was lost.
    ended: BTreeMap<String, &'static str>,
}

type Apply = (Vec<StreamSpec>, oneshot::Sender<Value>);

/// The node's log streams, shared by the action handler, the controller and the publisher.
#[derive(Clone)]
pub struct Hub {
    registry: Arc<Mutex<Registry>>,
    agent: AgentBucket,
    /// Room for the streams that their readers opened one by one.
    slots: Arc<Semaphore>,
    lists: Option<mpsc::UnboundedSender<Apply>>,
}

impl std::fmt::Debug for Hub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hub").finish_non_exhaustive()
    }
}

impl Hub {
    /// A hub that runs no streams: `apply` refuses.
    #[cfg(test)]
    pub fn detached() -> Self {
        Self {
            registry: Arc::default(),
            agent: agent_bucket(),
            slots: Arc::new(Semaphore::new(MAX_STREAMS)),
            lists: None,
        }
    }

    /// Starts the controller. The events of the streams on its list wait for [`Self::publish`].
    pub fn start() -> Self {
        let (lists, receiver) = mpsc::unbounded_channel();
        let hub = Self {
            registry: Arc::default(),
            agent: agent_bucket(),
            slots: Arc::new(Semaphore::new(MAX_STREAMS)),
            lists: Some(lists),
        };
        tokio::spawn(run_controller(hub.clone(), receiver, spawn_stream));
        hub
    }

    /// Publishes each listed stream's events on NATS, to `subject(stream)`, for as long as it is polled.
    pub async fn publish(self, client: async_nats::Client, subject: impl Fn(&str) -> String) {
        publish(self, client, subject).await;
    }

    /// Locks the registry. Holders only update its maps, so it is never poisoned by a panic while held.
    fn registry(&self) -> MutexGuard<'_, Registry> {
        self.registry
            .lock()
            .expect("the log registry lock is never held across a panic")
    }

    /// Hands the whole list to the controller and waits for the states it leaves. Called from a blocking thread.
    pub fn apply(&self, specs: Vec<StreamSpec>) -> Result<Value, String> {
        let lists = self
            .lists
            .as_ref()
            .ok_or("log streams are not available on this agent")?;
        let (answer, answered) = oneshot::channel();
        lists
            .send((specs, answer))
            .map_err(|_| "the log stream controller stopped".to_string())?;
        answered
            .blocking_recv()
            .map_err(|_| "the log stream controller stopped".into())
    }

    /// Opens the stream `spec` for one reader of its own, beside those of the list. It ends with the answer.
    pub fn open(&self, spec: StreamSpec) -> Result<Stream, String> {
        self.open_with(spec, spawn_stream)
    }

    fn open_with(
        &self,
        spec: StreamSpec,
        start: impl FnOnce(StreamSpec, Arc<StreamQueue>) -> JoinHandle<()>,
    ) -> Result<Stream, String> {
        let slot = Arc::clone(&self.slots).try_acquire_owned();
        let slot = slot
            .map_err(|_| format!("{LOG_LIMIT}: the node serves {MAX_STREAMS} live logs already"))?;
        let queue = Arc::new(StreamQueue::new(spec.id.clone(), Arc::clone(&self.agent)));
        let source = AbortOnDropHandle::new(start(spec, Arc::clone(&queue)));
        Ok(Stream {
            queue,
            source,
            due: VecDeque::new(),
            finished: false,
            _slot: slot,
        })
    }

    /// The events that are due at `now`, by stream, at most one batch per stream every 250 ms. A stream whose end goes
    /// out leaves the registry and is remembered as ended.
    fn flush(&self, now: Instant) -> Vec<(String, Vec<Frame>)> {
        let streams: Vec<_> = self.registry().streams.values().cloned().collect();
        let mut out = Vec::new();
        for queue in streams {
            let Ok(flush) = queue.flush(now) else {
                continue;
            };
            if flush.finished {
                let mut registry = self.registry();
                registry.streams.remove(&queue.id);
                let reason = queue.end_reason().unwrap_or(SOURCE_UNAVAILABLE);
                registry.ended.insert(queue.id.clone(), reason);
            }
            if !flush.frames.is_empty() {
                out.push((queue.id.clone(), flush.frames));
            }
        }
        out
    }

    /// Each listed stream's state: `running`, `ending` (its end waits to be sent) or `ended` with its reason.
    fn states(
        &self,
        running: &BTreeMap<String, Option<JoinHandle<()>>>,
        listed: &[String],
    ) -> Value {
        let registry = self.registry();
        let states: Vec<Value> = listed
            .iter()
            .map(
                |id| match (registry.streams.get(id), registry.ended.get(id)) {
                    (Some(queue), _)
                        if queue.end_reason().is_some() || !running.contains_key(id) =>
                    {
                        json!({"id": id, "state": "ending", "reason": queue.end_reason()})
                    }
                    (Some(_), _) => json!({"id": id, "state": "running"}),
                    (None, Some(reason)) => json!({"id": id, "state": "ended", "reason": reason}),
                    (None, None) => {
                        json!({"id": id, "state": "ended", "reason": SOURCE_UNAVAILABLE})
                    }
                },
            )
            .collect();
        Value::Array(states)
    }
}

/// One stream with a reader of its own. While the reader takes nothing the source goes on, and lines past the stream's queue
/// count as dropped. Dropped, it ends the source.
pub struct Stream {
    queue: Arc<StreamQueue>,
    source: AbortOnDropHandle<()>,
    due: VecDeque<Frame>,
    finished: bool,
    _slot: OwnedSemaphorePermit,
}

impl Log for Stream {
    async fn next(&mut self) -> Option<Vec<u8>> {
        loop {
            while let Some(frame) = self.due.pop_front() {
                if let Ok(body) = serde_json::to_vec(&frame) {
                    return Some(body);
                }
            }
            if self.finished {
                return None;
            }
            // Before the queue is read, so that nothing the source left there is missed.
            if self.source.is_finished() {
                self.queue.end(SOURCE_UNAVAILABLE);
            }
            if let Ok(flush) = self.queue.flush(Instant::now()) {
                self.finished = flush.finished;
                self.due = flush.frames.into();
            }
            if self.due.is_empty() && !self.finished {
                tokio::time::sleep(FLUSH_TICK).await;
            }
        }
    }
}

/// Publishes due events every [`FLUSH_TICK`].
async fn publish(hub: Hub, client: async_nats::Client, subject: impl Fn(&str) -> String) {
    let mut tick = tokio::time::interval(FLUSH_TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        for (stream, frames) in hub.flush(Instant::now()) {
            let subject = subject(&stream);
            for frame in frames {
                let Ok(body) = serde_json::to_vec(&frame) else {
                    continue;
                };
                if let Err(err) = client.publish(subject.clone(), body.into()).await {
                    tracing::warn!(%err, stream = %stream, "log event publish failed");
                }
            }
        }
    }
}

/// Starts the reader of one stream.
pub fn spawn_stream(spec: StreamSpec, queue: Arc<StreamQueue>) -> JoinHandle<()> {
    tokio::spawn(async move {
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
        // Keep the reader in this task so aborting the controller's handle also stops the reader.
        if std::panic::AssertUnwindSafe(reader)
            .catch_unwind()
            .await
            .is_err()
        {
            tracing::warn!("log stream reader panicked");
            queue.end(SOURCE_UNAVAILABLE);
        }
    })
}

struct Controller<F> {
    hub: Hub,
    /// The reader of each started stream. A reader that has finished keeps its entry with no handle, so the stream is
    /// not started again while the Hub still lists it.
    running: BTreeMap<String, Option<JoinHandle<()>>>,
    start: F,
}

impl<F: FnMut(StreamSpec, Arc<StreamQueue>) -> JoinHandle<()>> Controller<F> {
    fn reconcile(&mut self, specs: Vec<StreamSpec>) {
        let listed: BTreeSet<String> = specs.iter().map(|spec| spec.id.clone()).collect();
        let unlisted: Vec<String> = self
            .running
            .keys()
            .filter(|id| !listed.contains(*id))
            .cloned()
            .collect();
        for id in unlisted {
            self.stop(&id);
        }
        {
            let mut registry = self.hub.registry();
            // An end still waiting to be sent for a stream the Hub no longer lists is not needed.
            registry.streams.retain(|id, _| listed.contains(id));
            registry.ended.retain(|id, _| listed.contains(id));
        }
        for spec in specs {
            if self.running.contains_key(&spec.id) {
                continue;
            }
            let mut registry = self.hub.registry();
            if registry.streams.contains_key(&spec.id) {
                // Its end waits to be sent.
                continue;
            }
            if let Some(reason) = registry.ended.remove(&spec.id) {
                // The Hub still lists a stream whose end was sent, so the end may have been lost: send it again
                // instead of reading the source again.
                let queue = Arc::new(StreamQueue::new(
                    spec.id.clone(),
                    Arc::clone(&self.hub.agent),
                ));
                queue.end(reason);
                registry.streams.insert(spec.id.clone(), queue);
                continue;
            }
            let queue = Arc::new(StreamQueue::new(
                spec.id.clone(),
                Arc::clone(&self.hub.agent),
            ));
            registry.streams.insert(spec.id.clone(), Arc::clone(&queue));
            drop(registry);
            let id = spec.id.clone();
            let handle = (self.start)(spec, queue);
            self.running.insert(id, Some(handle));
        }
    }

    fn stop(&mut self, id: &str) {
        if let Some(handle) = self.running.remove(id).flatten() {
            handle.abort();
        }
        self.hub.registry().streams.remove(id);
    }

    /// Stops reading every stream after 60 seconds without a list, and ends each one after the lines it already read.
    /// The viewer opens a new stream that catches up, so no line is lost or repeated.
    fn fail_closed(&mut self) {
        let running = std::mem::take(&mut self.running);
        for (id, handle) in running {
            if let Some(handle) = handle {
                handle.abort();
            }
            if let Some(queue) = self.hub.registry().streams.get(&id) {
                queue.end(LIST_UNAVAILABLE);
            }
        }
    }

    /// Forgets the handles of readers that ended, keeping their entries.
    fn reap(&mut self) {
        for slot in self.running.values_mut() {
            if slot.as_ref().is_some_and(JoinHandle::is_finished) {
                *slot = None;
            }
        }
    }
}

/// Applies each list as it arrives and answers with the streams' states. Without a list for 60 seconds while a stream
/// runs, it stops all.
async fn run_controller(
    hub: Hub,
    mut lists: mpsc::UnboundedReceiver<Apply>,
    start: impl FnMut(StreamSpec, Arc<StreamQueue>) -> JoinHandle<()>,
) {
    let mut controller = Controller {
        hub,
        running: BTreeMap::new(),
        start,
    };
    let mut last_list: Option<Instant> = None;
    loop {
        let deadline = last_list.map(|at| at + FAIL_CLOSED);
        let armed = deadline.is_some() && !controller.running.is_empty();
        tokio::select! {
            list = lists.recv() => {
                let Some((specs, answer)) = list else {
                    let ids: Vec<String> = controller.running.keys().cloned().collect();
                    for id in ids {
                        controller.stop(&id);
                    }
                    return;
                };
                last_list = Some(Instant::now());
                controller.reap();
                let listed: Vec<String> = specs.iter().map(|spec| spec.id.clone()).collect();
                controller.reconcile(specs);
                let _ = answer.send(controller.hub.states(&controller.running, &listed));
            },
            () = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now)), if armed => {
                tracing::warn!("no log stream list for 60 seconds; ending every stream");
                controller.fail_closed();
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(id: &str) -> StreamSpec {
        StreamSpec {
            id: id.repeat(32),
            lines: 10,
            source: Source::Journal {
                guest: None,
                unit: "orbit-process-1-a.service".into(),
            },
        }
    }

    /// A reader that only waits, so the test controls the stream's lines.
    fn idle(_: StreamSpec, _: Arc<StreamQueue>) -> JoinHandle<()> {
        tokio::spawn(std::future::pending())
    }

    fn hub() -> Hub {
        Hub::detached()
    }

    #[tokio::test]
    async fn a_list_starts_and_stops_streams() {
        let mut c = Controller {
            hub: hub(),
            running: BTreeMap::new(),
            start: idle,
        };
        c.reconcile(vec![spec("a"), spec("b")]);
        assert_eq!(c.running.len(), 2);
        c.reconcile(vec![spec("b")]);
        assert_eq!(c.running.keys().collect::<Vec<_>>(), [&"b".repeat(32)]);
        assert!(!c.hub.registry().streams.contains_key(&"a".repeat(32)));
    }

    #[tokio::test]
    async fn an_ended_stream_is_not_read_again_and_its_end_is_sent_again() {
        let c_hub = hub();
        let mut c = Controller {
            hub: c_hub.clone(),
            running: BTreeMap::new(),
            start: idle,
        };
        c.reconcile(vec![spec("a")]);
        let id = "a".repeat(32);
        c_hub.registry().streams[&id].end(SOURCE_UNAVAILABLE);
        let sent = c_hub.flush(Instant::now());
        assert_eq!(sent[0].1.last().unwrap().event, "log.ended");
        assert!(c_hub.registry().ended.contains_key(&id));
        // The reader's entry stays, so the stream the Hub still lists is not read again.
        c.reconcile(vec![spec("a")]);
        assert!(c_hub.registry().streams.is_empty());
        // After a fail-closed stop the list names it again: its end goes out once more instead of a new read.
        c.fail_closed();
        c.reconcile(vec![spec("a")]);
        assert!(!c.running.contains_key(&id));
        let again = c_hub.flush(Instant::now());
        assert_eq!(again[0].1[0].data["reason"], SOURCE_UNAVAILABLE);
    }

    #[tokio::test(start_paused = true)]
    async fn without_a_list_for_60_seconds_every_stream_ends() {
        let h = hub();
        let (lists, receiver) = mpsc::unbounded_channel();
        tokio::spawn(run_controller(h.clone(), receiver, idle));
        let (answer, answered) = oneshot::channel();
        lists.send((vec![spec("a")], answer)).unwrap();
        let states = answered.await.unwrap();
        assert_eq!(states[0]["state"], "running");
        tokio::time::sleep(FAIL_CLOSED + Duration::from_secs(1)).await;
        let id = "a".repeat(32);
        assert_eq!(
            h.registry().streams[&id].end_reason(),
            Some(LIST_UNAVAILABLE)
        );
    }

    /// What a stream of its own sends until `last`, as the Hub reads it.
    async fn read(stream: &mut Stream, last: &str) -> Vec<Value> {
        let mut frames = Vec::new();
        let read = async {
            loop {
                let frame = stream.next().await.expect("the stream goes on");
                let frame: Value = serde_json::from_slice(&frame).unwrap();
                let ended = frame["data"]["lines"]
                    .as_array()
                    .is_some_and(|lines| lines.iter().any(|line| line == last))
                    || frame["event"] == last;
                frames.push(frame);
                if ended {
                    return;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(20), read)
            .await
            .unwrap();
        frames
    }

    /// A real source, an application's log, read by one reader: the newest lines, those that follow, redacted, and the end when
    /// the log goes away.
    #[tokio::test]
    async fn a_stream_of_its_own_follows_a_log_and_says_when_it_went_away() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let folder = root.join("srv/shop/storage/logs");
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("laravel.log");
        std::fs::write(&file, "one\ntwo\nthree\n").unwrap();
        let spec = StreamSpec {
            id: "c".repeat(32),
            lines: 2,
            source: Source::Laravel {
                root: root.display().to_string(),
                mount: None,
                application: "/srv/shop".into(),
                forbidden: Vec::new(),
            },
        };
        let mut stream = hub().open(spec).unwrap();
        let first = read(&mut stream, "three").await;
        assert_eq!(first[0]["event"], "log.lines");
        assert_eq!(first[0]["data"]["stream"], "c".repeat(32));
        assert_eq!(first[0]["data"]["lines"], json!(["two", "three"]));
        use std::io::Write as _;
        let mut log = std::fs::OpenOptions::new()
            .append(true)
            .open(&file)
            .unwrap();
        writeln!(log, "DB_PASSWORD=synthetic-hunter2\nfour").unwrap();
        let next = read(&mut stream, "four").await;
        assert!(!json!(next).to_string().contains("hunter2"), "{next:?}");
    }

    /// Dropping the stream ends its source, and leaves room for another one. A source that ended is told last.
    #[tokio::test]
    async fn a_dropped_stream_ends_its_source_and_a_node_serves_only_so_many() {
        let hub = hub();
        let source = Arc::new(());
        let start = |_: StreamSpec, _: Arc<StreamQueue>| {
            let held = Arc::clone(&source);
            tokio::spawn(async move {
                let _held = held;
                std::future::pending().await
            })
        };
        let mut streams: Vec<_> = (0..MAX_STREAMS)
            .map(|_| hub.open_with(spec("a"), start).unwrap())
            .collect();
        let refused = hub.open_with(spec("a"), start).err().unwrap();
        assert!(refused.starts_with("log.limit: "), "{refused}");
        assert_eq!(Arc::strong_count(&source), MAX_STREAMS + 1);
        streams.pop();
        while Arc::strong_count(&source) > MAX_STREAMS {
            tokio::task::yield_now().await;
        }
        let gone = |_: StreamSpec, queue: Arc<StreamQueue>| {
            tokio::spawn(async move {
                queue.push("last words".into());
            })
        };
        let mut stream = hub.open_with(spec("b"), gone).unwrap();
        let frames = read(&mut stream, "log.ended").await;
        assert_eq!(frames[0]["data"]["lines"], json!(["last words"]));
        assert_eq!(frames[1]["data"]["reason"], SOURCE_UNAVAILABLE);
        assert_eq!(stream.next().await, None);
    }

    #[test]
    fn a_detached_hub_refuses_lists() {
        assert_eq!(
            hub().apply(vec![]).unwrap_err(),
            "log streams are not available on this agent"
        );
    }
}
