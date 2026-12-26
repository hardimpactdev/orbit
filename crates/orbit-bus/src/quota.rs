//! What one principal may use, so that a faulty node cannot take the bus from the others.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use orbit_bus_proto::{MAX_FRAME, Principal, Refusal, code};

/// The limits of one principal, over all its connections. What a connection has on its way is bounded apart from them, by
/// its windows ([`Tuning`](orbit_bus_client::link::Tuning)).
#[derive(Debug, Clone, Copy)]
pub struct Quota {
    /// Connections at once.
    pub connections: usize,
    /// Open streams, the lasting ones included.
    pub streams: usize,
    /// Subscriptions, watches and services.
    pub subscriptions: usize,
    /// Bytes that wait for the principal to read them. One sender may fill a quarter of it, so a quarter has to hold the
    /// largest frame.
    pub waiting_bytes: usize,
    /// Bytes of the requests the bus takes from the principal at once. A request's room is taken before it is read.
    pub request_bytes: usize,
}

impl Quota {
    /// The limits of a node, a user or a bus.
    pub const CLIENT: Self = Self {
        connections: 16,
        streams: 256,
        subscriptions: 128,
        waiting_bytes: 5 * MAX_FRAME,
        request_bytes: 2 * MAX_FRAME,
    };
    /// The limits of the Hub, which talks to every node.
    pub const HUB: Self = Self {
        connections: 16,
        streams: 4096,
        subscriptions: 1024,
        waiting_bytes: 16 * MAX_FRAME,
        request_bytes: 16 * MAX_FRAME,
    };
}

/// What a [`Held`] counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Kind {
    Connections,
    Streams,
    Subscriptions,
    RequestBytes,
}

/// What one principal uses now.
#[derive(Debug)]
pub(crate) struct Usage {
    quota: Quota,
    used: Mutex<Used>,
}

#[derive(Debug, Default)]
struct Used {
    counts: HashMap<Kind, usize>,
    waiting: usize,
    waiting_from: HashMap<Principal, usize>,
}

/// A part of a [`Usage`]. Dropped, it is free again.
#[derive(Debug)]
pub(crate) struct Held {
    usage: Arc<Usage>,
    kind: Kind,
    amount: usize,
}

/// Bytes that wait for a principal. Dropped, they do not wait any more.
#[derive(Debug)]
pub(crate) struct Waiting {
    usage: Arc<Usage>,
    from: Principal,
    bytes: usize,
}

impl Usage {
    pub(crate) fn new(quota: Quota) -> Arc<Self> {
        Arc::new(Self {
            quota,
            used: Mutex::default(),
        })
    }

    fn used(&self) -> MutexGuard<'_, Used> {
        self.used.lock().unwrap_or_else(PoisonError::into_inner)
    }

    const fn limit(&self, kind: Kind) -> usize {
        match kind {
            Kind::Connections => self.quota.connections,
            Kind::Streams => self.quota.streams,
            Kind::Subscriptions => self.quota.subscriptions,
            Kind::RequestBytes => self.quota.request_bytes,
        }
    }

    /// Takes `amount` of `kind`.
    pub(crate) fn take(self: &Arc<Self>, kind: Kind, amount: usize) -> Result<Held, Refusal> {
        let mut used = self.used();
        let count = used.counts.entry(kind).or_default();
        let next = count.saturating_add(amount);
        if next > self.limit(kind) {
            let what = match kind {
                Kind::Connections => "connections",
                Kind::Streams => "open streams",
                Kind::Subscriptions => "subscriptions",
                Kind::RequestBytes => "bytes of requests",
            };
            let limit = self.limit(kind);
            return Err(Refusal::new(
                code::QUOTA,
                format_args!("at most {limit} {what}"),
            ));
        }
        *count = next;
        Ok(Held {
            usage: Arc::clone(self),
            kind,
            amount,
        })
    }

    /// Lets `bytes` from `from` wait for this principal.
    pub(crate) fn wait(
        self: &Arc<Self>,
        from: &Principal,
        bytes: usize,
    ) -> Result<Waiting, Refusal> {
        let mut used = self.used();
        let theirs = used.waiting_from.get(from).copied().unwrap_or_default();
        if used.waiting + bytes > self.quota.waiting_bytes
            || theirs + bytes > self.quota.waiting_bytes / 4
        {
            return Err(Refusal::new(
                code::QUOTA,
                "too many bytes wait for the receiver",
            ));
        }
        used.waiting += bytes;
        used.waiting_from.insert(from.clone(), theirs + bytes);
        Ok(Waiting {
            usage: Arc::clone(self),
            from: from.clone(),
            bytes,
        })
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        if let Some(count) = self.usage.used().counts.get_mut(&self.kind) {
            *count = count.saturating_sub(self.amount);
        }
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        let mut used = self.usage.used();
        used.waiting = used.waiting.saturating_sub(self.bytes);
        if let Some(theirs) = used.waiting_from.get_mut(&self.from) {
            *theirs = theirs.saturating_sub(self.bytes);
            if *theirs == 0 {
                used.waiting_from.remove(&self.from);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_sender_fills_a_quarter_and_everything_comes_back() {
        let usage = Usage::new(Quota {
            waiting_bytes: 100,
            streams: 2,
            ..Quota::CLIENT
        });
        let node = |name: &str| Principal::Node(name.into());
        let first = usage.wait(&node("noisy"), 25).unwrap();
        assert!(usage.wait(&node("noisy"), 1).is_err());
        let _others: Vec<_> = ["a", "b", "c"]
            .map(|name| usage.wait(&node(name), 25).unwrap())
            .into();
        assert!(usage.wait(&node("d"), 1).is_err());
        drop(first);
        assert!(usage.wait(&node("noisy"), 25).is_ok());

        let held = usage.take(Kind::Streams, 2).unwrap();
        assert_eq!(usage.take(Kind::Streams, 1).unwrap_err().code, code::QUOTA);
        drop(held);
        assert!(usage.take(Kind::Streams, 2).is_ok());
    }

    #[test]
    fn a_quarter_of_what_waits_holds_the_largest_frame() {
        for quota in [Quota::CLIENT, Quota::HUB] {
            assert!(quota.waiting_bytes / 4 > MAX_FRAME && quota.request_bytes >= MAX_FRAME);
        }
    }
}
