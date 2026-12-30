//! What is true of each chat of one Instance now, for the message bus ([`super::bus`]).
//!
//! There is no list of what happened. A chat has the end of its last turn with what followed it, its open requests, and one
//! statement of how it stands now ([`Event::Current`]). What is newer takes the place of what it makes untrue, whether the Hub
//! had that or not. The statement is whole, so a Hub that knows more or less than this relay ever saw, as after the agent
//! started anew, is right again once it has it.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use chrono::Utc;
use orbit_proto::conn::{Event, Observation, OpenRequest, RequestKind, Standing, is_later_run};
use tokio::sync::Notify;

use super::{Outbox, pending};

/// One thing that is true of a chat.
struct Fact {
    observation: Arc<Observation>,
    /// The Hub did not take it yet on this connection.
    due: bool,
}

impl Fact {
    fn new(observation: Observation) -> Self {
        Self {
            observation: Arc::new(observation),
            due: true,
        }
    }

    fn is(&self, observation: &Observation) -> bool {
        self.observation.event_id == observation.event_id
    }
}

struct Chat {
    /// Any observation of the chat: it says which chat this is.
    about: Observation,
    /// The newest run, once one is known, and how it stands as far as Conn said.
    run: Option<String>,
    standing: Standing,
    /// How the last turn ended, and then that its work settled or why nobody can tell.
    ended: Vec<Fact>,
    /// The open requests, oldest first.
    open: Vec<Fact>,
    /// The chat as it stands, with [`Event::Current`].
    now: Option<Fact>,
}

impl Chat {
    fn new(about: &Observation) -> Self {
        Self {
            about: about.clone(),
            run: None,
            standing: Standing::Running,
            ended: Vec::new(),
            open: Vec::new(),
            now: None,
        }
    }

    /// In the order the Hub gets them: the statement last, as it counts for all before it.
    fn facts(&mut self) -> impl Iterator<Item = &mut Fact> {
        self.ended
            .iter_mut()
            .chain(&mut self.open)
            .chain(&mut self.now)
    }

    /// `run` stands so, unless a later one is known.
    fn stands(&mut self, run: &str, standing: Standing) {
        if !self.run.as_ref().is_some_and(|now| is_later_run(now, run)) {
            self.run = Some(run.to_owned());
            self.standing = standing;
        }
    }

    fn observe(&mut self, observation: &Observation) {
        let fact = || Fact::new(observation.clone());
        match &observation.event {
            Event::TurnFinished { run_id } | Event::TurnFailed { run_id, .. } => {
                if !self.ended.first().is_some_and(|end| end.is(observation)) {
                    self.stands(run_id, Standing::Ended);
                    self.ended = vec![fact()];
                }
            }
            Event::WorkSettled { .. } | Event::WaitRefused { .. } => {
                if self.ended.iter().any(|end| end.is(observation)) {
                    return;
                }
                let settled = matches!(observation.event, Event::WorkSettled { .. });
                // A run that began since is not what settled.
                if settled && self.standing != Standing::Running {
                    self.standing = Standing::Settled;
                }
                self.ended.truncate(1);
                self.ended.push(fact());
            }
            Event::Input { run_id, .. } | Event::Approval { run_id, .. } => {
                if self.run.is_none() {
                    self.run.clone_from(run_id);
                }
                if !self.open.iter().any(|open| open.is(observation)) {
                    self.close(pending(&observation.event));
                    self.open.push(fact());
                }
            }
            Event::Cleared { request_id } => self.close(Some(request_id)),
            Event::Current {
                run_id, standing, ..
            } => {
                // Conn repeats a stop on each stream, also once the work after it settled.
                let known = self.standing == Standing::Settled && self.run.as_ref() == Some(run_id);
                if *standing != Standing::Stopped || !known {
                    self.stands(run_id, *standing);
                }
            }
        }
    }

    fn close(&mut self, request: Option<&str>) {
        self.open
            .retain(|open| pending(&open.observation.event) != request);
    }

    /// States the chat as it stands, when that changed.
    fn state(&mut self, gone: bool) {
        let Some(run_id) = self.run.clone() else {
            return;
        };
        let request = |open: &Fact| {
            let (kind, request_id, run_id) = match &open.observation.event {
                Event::Input { request_id, run_id } => (RequestKind::Input, request_id, run_id),
                Event::Approval { request_id, run_id } => {
                    (RequestKind::Approval, request_id, run_id)
                }
                _ => return None,
            };
            Some(OpenRequest {
                request_id: request_id.clone(),
                kind,
                run_id: run_id.clone(),
            })
        };
        let event = Event::Current {
            run_id,
            standing: if gone {
                Standing::Unreachable
            } else {
                self.standing
            },
            requests: self.open.iter().filter_map(request).collect(),
        };
        if self
            .now
            .as_ref()
            .is_some_and(|now| now.observation.event == event)
        {
            return;
        }
        let at = Utc::now();
        self.now = Some(Fact::new(Observation {
            event_id: format!("{}:current:{}", self.about.thread_id, at.timestamp_micros()),
            occurred_at: at,
            initial: false,
            event,
            ..self.about.clone()
        }));
    }
}

#[derive(Default)]
struct Known {
    chats: BTreeMap<String, Chat>,
    /// The Conn Server does not answer.
    gone: bool,
    /// More of what is true at this moment is still to be noted.
    partial: bool,
}

/// The chats of one Instance.
#[derive(Default)]
pub(super) struct Chats {
    known: Mutex<Known>,
    pub(super) changed: Notify,
}

impl Chats {
    fn known(&self) -> MutexGuard<'_, Known> {
        self.known.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The next observation for the Hub.
    pub(super) fn next(&self) -> Option<Arc<Observation>> {
        let mut known = self.known();
        if known.partial {
            return None;
        }
        known
            .chats
            .values_mut()
            .flat_map(Chat::facts)
            .find(|fact| fact.due)
            .map(|fact| Arc::clone(&fact.observation))
    }

    /// The Hub is done with `observation`. It may have become untrue meanwhile: what took its place is still due.
    pub(super) fn taken(&self, observation: &Arc<Observation>) {
        let mut known = self.known();
        let chat = known.chats.get_mut(&observation.thread_id);
        let fact = chat.and_then(|chat| {
            chat.facts()
                .find(|fact| Arc::ptr_eq(&fact.observation, observation))
        });
        if let Some(fact) = fact {
            fact.due = false;
        }
    }

    /// Everything is to be told again.
    pub(super) fn again(&self) {
        let mut known = self.known();
        for fact in known.chats.values_mut().flat_map(Chat::facts) {
            fact.due = true;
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
        let mut known = self.known();
        known.partial = true;
        known
            .chats
            .entry(status.thread_id.clone())
            .or_insert_with(|| Chat::new(&status))
            .observe(&status);
    }

    fn synchronized(&self, seen: &HashMap<String, bool>) {
        let mut known = self.known();
        (known.partial, known.gone) = (true, false);
        known.chats.retain(|thread, chat| {
            let goes_on = seen.get(thread).copied();
            if goes_on != Some(true) && chat.standing == Standing::Running {
                chat.standing = Standing::Stopped;
            }
            // A chat that is gone from Conn goes here too, once the Hub knows how it stands.
            chat.state(false);
            goes_on.is_some() || chat.facts().any(|fact| fact.due)
        });
    }

    fn unreachable(&self) {
        let mut known = self.known();
        (known.partial, known.gone) = (true, true);
    }

    fn commit(&self) {
        let mut known = self.known();
        if !std::mem::take(&mut known.partial) {
            return;
        }
        let gone = known.gone;
        for chat in known.chats.values_mut() {
            chat.state(gone);
        }
        drop(known);
        self.changed.notify_one();
    }
}

#[cfg(test)]
#[path = "chats_tests.rs"]
mod tests;
