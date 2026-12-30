//! What is true of each chat of one Instance now, and telling the Hub over the message bus.
//!
//! There is no list of what happened. A chat has the end of its last turn with what followed it, whether its run was stopped,
//! and its open requests. What is newer takes the place of what it makes untrue, whether the Hub had that or not. All of it
//! is told on each connection of the node and to each run of the Hub. The Hub knows by itself what it had before
//! ([`orbit_proto::ask::CHAT`]), so nothing here remembers where the Hub was.
//!
//! One observation is on its way at a time, and nothing of the Instance goes before the Hub took it.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use chrono::Utc;
use orbit_bus_client::Client;
use orbit_bus_client::client::Status;
use orbit_bus_client::proto::Id;
use orbit_bus_client::proto::control::HubPresence;
use orbit_proto::ask;
use orbit_proto::conn::{Event, Observation, is_later_run};
use tokio::sync::{Notify, watch};

use super::{Outbox, pending};

/// How long the Hub may take for one observation: its extensions act on it first. What they do goes on after that, and the
/// next call finds what became of it.
const ANSWER: Duration = Duration::from_secs(60);
/// The first pause after an observation that the Hub did not take, and the longest. It doubles each time. The Hub drops one
/// that its extensions refused five times, and what they wait for, such as a task's lock, can take a minute.
pub(super) const PAUSE: Duration = Duration::from_secs(5);
const LONGEST_PAUSE: Duration = Duration::from_secs(30);

/// The Hub as this node reaches it now: the node's connection, and the run of the Hub.
type Reach = Option<(Id, Id)>;

/// Watches where the Hub is.
pub(super) struct Hub {
    status: watch::Receiver<Status>,
    presence: watch::Receiver<HubPresence>,
}

impl Hub {
    pub(super) fn of(client: &Client) -> Self {
        Self {
            status: client.status(),
            presence: client.hub(),
        }
    }

    pub(super) fn reach(&self) -> Reach {
        let connection = self.status.borrow().connected.as_ref()?.connection_id;
        match *self.presence.borrow() {
            HubPresence::Online { hub_session_id } => Some((connection, hub_session_id)),
            HubPresence::Offline => None,
        }
    }

    /// Waits until the Hub is reached in another way than `on`, or no more.
    pub(super) async fn moved(&mut self, on: Reach) {
        while self.reach() == on {
            let changed = tokio::select! {
                changed = self.status.changed() => changed,
                changed = self.presence.changed() => changed,
            };
            if changed.is_err() {
                // The client holds both senders, and whoever waits here holds the client.
                std::future::pending::<()>().await;
            }
        }
    }
}

/// One thing that is true of a chat.
struct Fact {
    observation: Arc<Observation>,
    /// The Hub did not take it yet on this connection.
    due: bool,
    /// It went out at least once, so the Hub may know it.
    sent: bool,
}

impl Fact {
    fn new(observation: Observation) -> Self {
        Self {
            observation: Arc::new(observation),
            due: true,
            sent: false,
        }
    }

    fn is(&self, observation: &Observation) -> bool {
        self.observation.event_id == observation.event_id
    }
}

#[derive(Default)]
struct Chat {
    /// The run that goes on, as the [`Event::TurnStopped`] that is true once its Conn Server is gone.
    running: Option<Observation>,
    /// Requests that are open no more, and that the Hub may still take for open. Each goes once the Hub took it.
    cleared: Vec<Fact>,
    /// How the last turn ended, and then that its work settled or why nobody can tell.
    ended: Vec<Fact>,
    /// The run after that end was stopped.
    stopped: Option<Fact>,
    /// The open requests, oldest first.
    open: Vec<Fact>,
}

impl Chat {
    /// In the order the Hub gets them. It asks what became of a stopped run only while no request is open.
    fn facts(&mut self) -> impl Iterator<Item = &mut Fact> {
        self.cleared
            .iter_mut()
            .chain(&mut self.ended)
            .chain(&mut self.stopped)
            .chain(&mut self.open)
    }

    /// Nothing goes on that began before `run` ended.
    fn over(&mut self, run: &str) {
        self.running
            .take_if(|stop| !is_later_run(stopped_run(stop), run));
    }

    fn observe(&mut self, observation: &Observation) {
        let fact = || Fact::new(observation.clone());
        match &observation.event {
            Event::TurnFinished { run_id } | Event::TurnFailed { run_id, .. } => {
                self.over(run_id);
                if !self.ended.first().is_some_and(|end| end.is(observation)) {
                    self.ended = vec![fact()];
                    self.stopped = None;
                }
            }
            Event::WorkSettled { .. } | Event::WaitRefused { .. } => {
                if !self.ended.iter().any(|end| end.is(observation)) {
                    self.ended.truncate(1);
                    self.ended.push(fact());
                }
            }
            Event::TurnStopped { run_id } => {
                self.over(run_id);
                if !self.stopped.as_ref().is_some_and(|it| it.is(observation)) {
                    self.stopped = Some(fact());
                }
            }
            Event::Input { request_id, .. } | Event::Approval { request_id, .. } => {
                self.cleared.retain(|it| cleared(it) != Some(request_id));
                if !self.open.iter().any(|open| open.is(observation)) {
                    self.open
                        .retain(|open| pending(&open.observation.event) != Some(request_id));
                    self.open.push(fact());
                }
            }
            Event::Cleared { request_id } => {
                let known = self
                    .open
                    .iter()
                    .position(|open| pending(&open.observation.event) == Some(request_id))
                    .map(|at| self.open.remove(at));
                // One that opened and closed here before it went out is nothing to the Hub. One that was open when the relay
                // began can be known to it from an earlier run of the agent.
                let unknown = known.is_some_and(|open| !open.sent && !open.observation.initial);
                if !unknown
                    && !self
                        .cleared
                        .iter()
                        .any(|it| cleared(it) == Some(request_id))
                {
                    self.cleared.push(fact());
                }
            }
        }
    }

    /// The run that goes on, as what its Conn Server's end makes of it. Any other one is over: a Conn Server that restarts goes
    /// on in a new run.
    fn runs(&mut self, stop: Observation) {
        let run = stopped_run(&stop);
        if self
            .running
            .as_ref()
            .is_some_and(|it| stopped_run(it) != run)
        {
            self.stop();
        }
        self.stopped
            .take_if(|it| stopped_run(&it.observation) == run);
        self.running = Some(stop);
    }

    /// Its run goes on no more, and nobody said how it ended.
    fn stop(&mut self) {
        if let Some(stop) = self.running.take() {
            self.observe(&Observation {
                occurred_at: Utc::now(),
                initial: false,
                ..stop
            });
        }
    }
}

fn cleared(fact: &Fact) -> Option<&String> {
    match &fact.observation.event {
        Event::Cleared { request_id } => Some(request_id),
        _ => None,
    }
}

fn stopped_run(stop: &Observation) -> &str {
    match &stop.event {
        Event::TurnStopped { run_id } => run_id,
        _ => "",
    }
}

#[derive(Default)]
struct Known {
    chats: BTreeMap<String, Chat>,
    /// More of what is true at this moment is still to be noted.
    partial: bool,
}

/// The chats of one Instance.
pub(super) struct Chats {
    known: Mutex<Known>,
    changed: Notify,
    pause: Duration,
}

impl Chats {
    pub(super) fn new(pause: Duration) -> Self {
        Self {
            known: Mutex::default(),
            changed: Notify::new(),
            pause,
        }
    }

    fn known(&self) -> MutexGuard<'_, Known> {
        self.known.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn change(&self, thread: &str, change: impl FnOnce(&mut Chat)) {
        let mut known = self.known();
        known.partial = true;
        change(known.chats.entry(thread.to_owned()).or_default());
    }

    /// The next observation for the Hub.
    fn next(&self) -> Option<Arc<Observation>> {
        let mut known = self.known();
        if known.partial {
            return None;
        }
        let fact = known
            .chats
            .values_mut()
            .flat_map(Chat::facts)
            .find(|fact| fact.due)?;
        fact.sent = true;
        Some(Arc::clone(&fact.observation))
    }

    /// The Hub is done with `observation`. It may have become untrue meanwhile: what took its place is still due.
    fn taken(&self, observation: &Arc<Observation>) {
        let mut known = self.known();
        let Some(chat) = known.chats.get_mut(&observation.thread_id) else {
            return;
        };
        let same = |fact: &Fact| Arc::ptr_eq(&fact.observation, observation);
        chat.cleared.retain(|fact| !same(fact));
        for fact in chat.facts().filter(|fact| same(fact)) {
            fact.due = false;
        }
    }

    /// Everything is to be told again.
    fn again(&self) {
        let mut known = self.known();
        for fact in known.chats.values_mut().flat_map(Chat::facts) {
            fact.due = true;
        }
    }

    /// Tells the Hub on `subject` for as long as it is polled.
    pub(super) async fn tell(&self, client: &Client, subject: &str) {
        let mut hub = Hub::of(client);
        let mut on = None;
        let mut pause = self.pause;
        loop {
            let now = hub.reach();
            if now != on {
                on = now;
                pause = self.pause;
                self.again();
            }
            let next = if on.is_some() { self.next() } else { None };
            let Some(observation) = next else {
                tokio::select! {
                    () = hub.moved(on) => {}
                    () = self.changed.notified() => {}
                }
                continue;
            };
            let body = serde_json::to_vec(&*observation).expect("Conn observations are JSON");
            let answer = tokio::select! {
                biased;
                // The answer may be lost with the connection, and all is told again anyway.
                () = hub.moved(on) => continue,
                answer = client.call(subject, body.into(), ANSWER) => answer,
            };
            let Err(error) = answer else {
                self.taken(&observation);
                pause = self.pause;
                continue;
            };
            let (instance, code) = (observation.instance_id, error.code().unwrap_or("bus.lost"));
            if code == ask::INVALID {
                tracing::warn!(instance, code, "the Hub cannot read a Conn observation");
                self.taken(&observation);
                continue;
            }
            tracing::debug!(instance, code, "the Hub did not take a Conn observation");
            tokio::select! {
                () = hub.moved(on) => {}
                () = tokio::time::sleep(pause) => {}
            }
            pause = (pause * 2).min(LONGEST_PAUSE);
        }
    }
}

impl Outbox for Chats {
    const RUNS: bool = true;

    async fn publish(&self, observation: &Observation) {
        // Only the status leaves the node: Conn Server can put any text into the rest.
        let status = Observation {
            event: observation.event.status(orbit_redact::plain_word),
            ..observation.clone()
        };
        self.change(&status.thread_id, |chat| chat.observe(&status));
    }

    fn running(&self, stop: Observation) {
        self.change(&stop.thread_id.clone(), |chat| chat.runs(stop));
    }

    fn synchronized(&self, seen: &HashMap<String, bool>) {
        let mut known = self.known();
        known.partial = true;
        known.chats.retain(|thread, chat| {
            let runs = seen.get(thread).copied();
            if runs != Some(true) {
                chat.stop();
            }
            // A chat that is gone from Conn goes here too, once the Hub knows how it ended.
            runs.is_some() || chat.facts().any(|fact| fact.due)
        });
    }

    fn unreachable(&self) {
        let mut known = self.known();
        known.partial = true;
        known.chats.values_mut().for_each(Chat::stop);
    }

    fn commit(&self) {
        let partial = std::mem::take(&mut self.known().partial);
        if partial {
            self.changed.notify_one();
        }
    }
}

#[cfg(test)]
#[path = "chats_tests.rs"]
mod tests;
