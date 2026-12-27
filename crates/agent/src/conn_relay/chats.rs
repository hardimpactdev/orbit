//! What the Hub should know of each chat now ([`orbit_proto::conn::Chat`]), and telling it.
//!
//! A report says all that is true of its chat now, so the newest takes the place of the one before: there is one per chat and
//! no list of what happened. It is told until the Hub takes it, or a newer one is there. All go again when the Hub comes back.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use chrono::Utc;
use orbit_proto::ask;
use orbit_proto::conn::{Chat, Event, Observation};
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio::time::Instant;

use super::pending;
use crate::bus::Bus;

/// How long the Hub may take for one report: its extensions act on it first.
const ANSWER: Duration = Duration::from_secs(30);
/// The first and the longest pause after a refused report. It doubles each time.
const RETRY: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(60);
/// The reports on their way at once.
const SENDING: usize = 8;

/// The Instance and the thread.
type Key = (u64, String);

struct Known {
    /// How the last turn ended, and then that the work after it settled or why nobody can tell.
    ended: Vec<Observation>,
    open: Vec<Observation>,
    /// Any event of the chat: it says which chat this is.
    any: Observation,
    /// It changed since the last commit.
    changed: bool,
    report: Option<Arc<Chat>>,
    /// The report is still to be told.
    due: bool,
    sending: bool,
    pause: Duration,
    at: Instant,
}

impl Known {
    fn observe(&mut self, observation: &Observation) {
        self.any = observation.clone();
        self.changed = true;
        match &observation.event {
            Event::TurnFinished { .. } | Event::TurnFailed { .. } => {
                self.ended = vec![observation.clone()];
            }
            Event::WorkSettled { .. } | Event::WaitRefused { .. } => {
                self.ended.truncate(1);
                self.ended.push(observation.clone());
            }
            Event::Input { .. } | Event::Approval { .. } => {
                let id = pending(&observation.event);
                self.open.retain(|open| pending(&open.event) != id);
                self.open.push(observation.clone());
            }
            Event::Cleared { request_id } => {
                self.open
                    .retain(|open| pending(&open.event) != Some(request_id));
            }
            Event::Open { .. } => {}
        }
    }

    fn commit(&mut self) {
        let now = Utc::now();
        let requests = self
            .open
            .iter()
            .filter_map(|open| pending(&open.event).map(str::to_owned))
            .collect();
        let thread = &self.any.thread_id;
        self.report = Some(Arc::new(Chat {
            ended: self.ended.clone(),
            open: self.open.clone(),
            now: Observation {
                // A name of its own for each change; the same report told again keeps it.
                event_id: format!("{thread}:open:{}", now.timestamp_micros()),
                occurred_at: now,
                initial: false,
                event: Event::Open { requests },
                ..self.any.clone()
            },
        }));
        self.changed = false;
        self.renew();
    }

    fn renew(&mut self) {
        self.due = self.report.is_some();
        self.pause = RETRY;
        self.at = Instant::now();
    }
}

/// The chats of this node's Instances.
#[derive(Clone, Default)]
pub(super) struct Chats(Arc<Inner>);

#[derive(Default)]
struct Inner {
    known: Mutex<BTreeMap<Key, Known>>,
    changed: Notify,
}

impl Chats {
    fn known(&self) -> MutexGuard<'_, BTreeMap<Key, Known>> {
        self.0.known.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn change(&self, observation: &Observation, change: impl FnOnce(&mut Known)) {
        let key = (observation.instance_id, observation.thread_id.clone());
        let mut known = self.known();
        change(known.entry(key).or_insert_with(|| Known {
            ended: Vec::new(),
            open: Vec::new(),
            any: observation.clone(),
            changed: true,
            report: None,
            due: false,
            sending: false,
            pause: RETRY,
            at: Instant::now(),
        }));
    }

    /// Notes what happened in a chat. It is told once it is committed.
    pub(super) fn observe(&self, observation: &Observation) {
        self.change(observation, |known| known.observe(observation));
    }

    /// Notes that a chat exists, by any event of it: the Hub then learns that nothing is open in it.
    pub(super) fn exists(&self, any: &Observation) {
        self.change(any, |_| {});
    }

    /// Everything noted of `instance` is true together now: what changed is told.
    pub(super) fn commit(&self, instance: u64) {
        let mut any = false;
        for (_, known) in self
            .known()
            .iter_mut()
            .filter(|((id, _), known)| *id == instance && known.changed)
        {
            known.commit();
            any = true;
        }
        if any {
            self.0.changed.notify_one();
        }
    }

    /// The node follows `instance` no more.
    #[cfg(test)]
    pub(super) fn newest(&self, instance: u64, thread: &str) -> Option<Arc<Chat>> {
        self.known()
            .get(&(instance, thread.to_owned()))?
            .report
            .clone()
    }

    pub(super) fn forget(&self, instance: u64) {
        self.known().retain(|(id, _), _| *id != instance);
    }

    /// Tells the Hub, for as long as the agent runs.
    pub(super) async fn tell(&self, bus: &Bus) {
        let (mut again, mut hub) = (bus.again(), bus.hub());
        let mut telling = JoinSet::new();
        loop {
            let online = *hub.borrow_and_update();
            let next = if online {
                self.start(bus, &mut telling)
            } else {
                None
            };
            let retry = async {
                match next {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = again.wait() => self.known().values_mut().for_each(Known::renew),
                _ = hub.changed() => {}
                () = self.0.changed.notified() => {}
                () = retry => {}
                Some(told) = telling.join_next(), if !telling.is_empty() => {
                    if let Ok((key, chat, taken)) = told {
                        self.told(&key, &chat, taken);
                    }
                }
            }
        }
    }

    /// Starts to tell what is due, and answers when the next one is.
    fn start(&self, bus: &Bus, telling: &mut JoinSet<(Key, Arc<Chat>, bool)>) -> Option<Instant> {
        let now = Instant::now();
        let mut next: Option<Instant> = None;
        for (key, known) in self.known().iter_mut() {
            let Some(chat) = known.report.clone().filter(|_| known.due && !known.sending) else {
                continue;
            };
            if known.at > now {
                next = Some(next.map_or(known.at, |next| next.min(known.at)));
                continue;
            }
            if telling.len() >= SENDING {
                // The end of any of them starts the next.
                break;
            }
            known.sending = true;
            let (bus, key) = (bus.clone(), key.clone());
            telling.spawn(async move {
                let told = bus.ask::<()>(ask::CHAT, &*chat, ANSWER).await;
                if let Err(error) = &told {
                    tracing::debug!(%error, instance = key.0, "the Hub did not take a chat's report");
                }
                (key, chat, told.is_ok())
            });
        }
        next
    }

    fn told(&self, key: &Key, chat: &Arc<Chat>, taken: bool) {
        let mut all = self.known();
        let Some(known) = all.get_mut(key) else {
            return;
        };
        known.sending = false;
        // A newer report goes at once.
        let newest = known
            .report
            .as_ref()
            .is_some_and(|report| Arc::ptr_eq(report, chat));
        if !newest {
            return;
        }
        if taken {
            known.due = false;
        } else {
            known.at = Instant::now() + known.pause;
            known.pause = (known.pause * 2).min(RETRY_MAX);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use orbit_bus_proto::Refusal;
    use serde_json::{Value, json};

    use super::*;
    use crate::test_bus::{Fleet, within};

    fn part(id: &str, event: Event) -> Observation {
        Observation {
            instance_id: 7,
            event_id: id.into(),
            thread_id: "t".into(),
            project_id: "p".into(),
            delegated: false,
            occurred_at: Utc::now(),
            initial: false,
            event,
        }
    }

    fn question(id: &str) -> Observation {
        let event = Event::Input {
            request_id: id.into(),
            run_id: Some("r".into()),
        };
        part(id, event)
    }

    fn end(run: &str) -> Observation {
        part(run, Event::TurnFinished { run_id: run.into() })
    }

    fn report(chats: &Chats) -> Arc<Chat> {
        let known = chats.known();
        let report = known[&(7, "t".to_owned())].report.clone().unwrap();
        assert!(report.is_valid());
        report
    }

    fn ids(parts: &[Observation]) -> Vec<&str> {
        parts.iter().map(|part| part.event_id.as_str()).collect()
    }

    /// Both questions of a snapshot are told together: a report with only the first would say that the other was answered.
    #[test]
    fn a_report_holds_all_that_is_open_and_replaces_the_one_before() {
        let chats = Chats::default();
        chats.observe(&question("a"));
        chats.observe(&question("b"));
        assert!(chats.known()[&(7, "t".to_owned())].report.is_none());
        chats.commit(7);
        let first = report(&chats);
        assert_eq!(ids(&first.open), ["a", "b"]);
        let cleared = Event::Cleared {
            request_id: "a".into(),
        };
        chats.observe(&part("c", cleared));
        chats.commit(7);
        let second = report(&chats);
        assert_eq!(ids(&second.open), ["b"]);
        assert_eq!(
            second.now.event,
            Event::Open {
                requests: vec!["b".into()]
            }
        );
        chats.commit(7);
        assert!(Arc::ptr_eq(&second, &report(&chats)), "nothing changed");
        chats.forget(7);
        assert!(chats.known().is_empty());
    }

    /// However many turns ended while the Hub refused, the report has the last one, and what is open now.
    #[test]
    fn a_report_has_only_the_last_end_and_what_followed_it() {
        let chats = Chats::default();
        let settled = |run: &str| Event::WorkSettled { run_id: run.into() };
        for n in 0..40 {
            chats.observe(&end(&format!("r{n}")));
        }
        chats.observe(&part("s39", settled("r39")));
        chats.observe(&part("s39-again", settled("r39")));
        chats.observe(&question("a"));
        chats.commit(7);
        let told = report(&chats);
        assert_eq!(ids(&told.ended), ["r39", "s39-again"]);
        assert_eq!(ids(&told.open), ["a"]);
        chats.observe(&end("r40"));
        chats.commit(7);
        assert_eq!(ids(&report(&chats).ended), ["r40"]);
    }

    /// A question stays at the node until the Hub took it, however often that fails.
    #[tokio::test(start_paused = true)]
    async fn a_refused_report_stays_due_until_it_is_taken() {
        let chats = Chats::default();
        chats.observe(&question("a"));
        chats.commit(7);
        let (key, chat) = ((7, "t".to_owned()), report(&chats));
        for _ in 0..50 {
            chats.told(&key, &chat, false);
            let known = chats.known();
            let known = &known[&key];
            assert!(known.due && known.at <= Instant::now() + RETRY_MAX);
        }
        chats.told(&key, &chat, true);
        assert!(!chats.known()[&key].due);
    }

    /// A running chat without questions is told too: what the Hub took for open was answered while the agent was away.
    #[test]
    fn a_chat_that_only_exists_is_told_with_nothing_open() {
        let chats = Chats::default();
        chats.exists(&end("r1"));
        chats.commit(7);
        let told = report(&chats);
        assert!(told.ended.is_empty() && told.open.is_empty());
        assert_eq!(told.now.event, Event::Open { requests: vec![] });
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_report_is_told_again_and_all_go_when_the_hub_is_back() {
        let fleet = Fleet::new("mini").await;
        let refuse = Arc::new(AtomicBool::new(true));
        fleet.on(ask::CHAT, {
            let refuse = Arc::clone(&refuse);
            move |_| {
                if refuse.swap(false, Ordering::SeqCst) {
                    return Err(Refusal::new("hub.failed", "not now"));
                }
                Ok(Value::Null)
            }
        });
        let bus = fleet.agent();
        let chats = Chats::default();
        let telling = {
            let chats = chats.clone();
            tokio::spawn(async move { chats.tell(&bus).await })
        };
        chats.observe(&question("a"));
        chats.commit(7);
        within(|| fleet.asked(ask::CHAT).len() == 2).await;
        let asked = fleet.asked(ask::CHAT);
        assert_eq!(asked[0], asked[1]);
        assert_eq!(asked[1]["now"]["requests"], json!(["a"]));
        fleet.restart_hub().await;
        within(|| fleet.asked(ask::CHAT).len() == 3).await;
        assert_eq!(fleet.asked(ask::CHAT)[2], asked[1]);
        telling.abort();
    }
}
