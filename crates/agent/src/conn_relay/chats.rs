//! What the Hub should know of each chat now ([`orbit_proto::conn::Chat`]), and telling it.
//!
//! A chat's newest report takes the place of the one before. All of them go again when the Hub comes back. A report the Hub
//! refuses is told again a few times and then waits for the chat's next change.

use std::collections::{BTreeMap, HashSet};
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
/// The first pause after a refused report. It doubles each time.
const RETRY: Duration = Duration::from_secs(1);
/// How often a report is told before it waits for the chat's next change.
const TRIES: u32 = 5;
/// The reports on their way at once.
const SENDING: usize = 8;
/// The ends the Hub has not taken yet that one chat keeps, at most.
const ENDS: usize = 16;

/// The Instance and the thread.
type Key = (u64, String);

struct Known {
    /// How turns ended: the last end with what followed it, and the ends before it that the Hub has not taken yet.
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
    tries: u32,
    at: Instant,
}

impl Known {
    fn observe(&mut self, observation: &Observation) {
        self.any = observation.clone();
        self.changed = true;
        match &observation.event {
            Event::TurnFinished { .. }
            | Event::TurnFailed { .. }
            | Event::WorkSettled { .. }
            | Event::WaitRefused { .. } => {
                self.ended.push(observation.clone());
                if self.ended.len() > ENDS {
                    self.ended.remove(0);
                }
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
        self.tries = 0;
        self.at = Instant::now();
    }

    /// The Hub took `told`: only the last end, with what followed it, is needed from it.
    fn taken(&mut self, told: &Chat) {
        let taken: HashSet<_> = told.ended.iter().map(|end| &end.event_id).collect();
        let ends = |end: &Observation| {
            matches!(
                end.event,
                Event::TurnFinished { .. } | Event::TurnFailed { .. }
            )
        };
        let last = self.ended.iter().rposition(ends).unwrap_or(0);
        let mut index = 0;
        self.ended.retain(|end| {
            index += 1;
            index > last || !taken.contains(&end.event_id)
        });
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
            tries: 0,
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
        if taken {
            known.taken(chat);
        }
        // A newer report goes at once.
        let newest = known
            .report
            .as_ref()
            .is_some_and(|report| Arc::ptr_eq(report, chat));
        if !newest {
            return;
        }
        known.tries += 1;
        if taken || known.tries >= TRIES {
            known.due = false;
            if !taken {
                tracing::warn!(
                    instance = key.0,
                    "the Hub refused a chat's report; it waits for the chat's next change"
                );
            }
        } else {
            known.at = Instant::now() + RETRY * 2u32.pow(known.tries - 1);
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

    /// Two turns can end before the Hub takes a report. It learns of both, and afterwards only of the last.
    #[test]
    fn an_end_the_hub_has_not_taken_is_not_lost_to_the_next() {
        let chats = Chats::default();
        let settled = Event::WorkSettled {
            run_id: "r2".into(),
        };
        for part in [end("r1"), end("r2"), part("s2", settled)] {
            chats.observe(&part);
        }
        chats.commit(7);
        let told = report(&chats);
        assert_eq!(ids(&told.ended), ["r1", "r2", "s2"]);
        chats.told(&(7, "t".into()), &told, true);
        chats.observe(&question("a"));
        chats.commit(7);
        assert_eq!(ids(&report(&chats).ended), ["r2", "s2"]);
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
