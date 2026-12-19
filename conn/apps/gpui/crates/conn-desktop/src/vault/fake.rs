//! A deterministic in-process [`VaultTransport`] for tests.
//!
//! [`FakeVault`] answers each request with whatever its responder returns for the parsed JSON
//! request, and counts what happens to each exchange, so tests can prove that calls settle once
//! and that cancelled calls release everything they held.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::Value;

use super::transport::{ExchangeFuture, TransportError, VaultRequestFrame, VaultTransport};

/// What [`FakeVault`] does with one request.
#[derive(Debug, Clone)]
pub enum FakeReply {
    /// Replies with this JSON object. An `id` is added from the request when it has none.
    Json(Value),
    /// Replies with these exact bytes.
    Raw(Vec<u8>),
    /// Fails the exchange.
    Fail(TransportError),
    /// Never answers, like a Vault waiting on a person who never comes.
    Hang,
    /// Waits, then does the inner reply.
    After(Duration, Box<FakeReply>),
}

impl FakeReply {
    /// Does `reply` after `delay`.
    #[must_use]
    pub fn after(delay: Duration, reply: Self) -> Self {
        Self::After(delay, Box::new(reply))
    }
}

type Responder = dyn Fn(&Value) -> FakeReply + Send + Sync;

#[derive(Default)]
struct Counters {
    started: AtomicUsize,
    in_flight: AtomicUsize,
    peak: AtomicUsize,
    settled: AtomicUsize,
    dropped: AtomicUsize,
}

/// A scripted Vault. Cloning shares the responder and the counters.
#[derive(Clone)]
pub struct FakeVault {
    respond: Arc<Responder>,
    counters: Arc<Counters>,
}

impl std::fmt::Debug for FakeVault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FakeVault")
            .field("started", &self.started())
            .field("in_flight", &self.in_flight())
            .finish_non_exhaustive()
    }
}

impl FakeVault {
    /// A Vault that answers each parsed request with `respond(&request)`.
    pub fn new(respond: impl Fn(&Value) -> FakeReply + Send + Sync + 'static) -> Self {
        Self {
            respond: Arc::new(respond),
            counters: Arc::default(),
        }
    }

    /// A Vault that gives every request the same answer.
    #[must_use]
    pub fn always(reply: FakeReply) -> Self {
        Self::new(move |_| reply.clone())
    }

    /// Exchanges that reached the transport.
    #[must_use]
    pub fn started(&self) -> usize {
        self.counters.started.load(Ordering::SeqCst)
    }

    /// Exchanges started and not yet finished or dropped.
    #[must_use]
    pub fn in_flight(&self) -> usize {
        self.counters.in_flight.load(Ordering::SeqCst)
    }

    /// The most exchanges that were ever in flight at once.
    #[must_use]
    pub fn peak(&self) -> usize {
        self.counters.peak.load(Ordering::SeqCst)
    }

    /// Exchanges that resolved with a reply or an error.
    #[must_use]
    pub fn settled(&self) -> usize {
        self.counters.settled.load(Ordering::SeqCst)
    }

    /// Exchanges whose future was dropped before it resolved.
    #[must_use]
    pub fn dropped(&self) -> usize {
        self.counters.dropped.load(Ordering::SeqCst)
    }
}

/// Counts one exchange as in flight until it settles or is dropped.
struct InFlight {
    counters: Arc<Counters>,
    settled: bool,
}

impl InFlight {
    fn start(counters: &Arc<Counters>) -> Self {
        counters.started.fetch_add(1, Ordering::SeqCst);
        let now = counters.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        counters.peak.fetch_max(now, Ordering::SeqCst);
        Self {
            counters: Arc::clone(counters),
            settled: false,
        }
    }

    fn settle<T>(mut self, outcome: T) -> T {
        self.settled = true;
        self.counters.settled.fetch_add(1, Ordering::SeqCst);
        outcome
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.counters.in_flight.fetch_sub(1, Ordering::SeqCst);
        if !self.settled {
            self.counters.dropped.fetch_add(1, Ordering::SeqCst);
        }
    }
}

impl VaultTransport for FakeVault {
    fn exchange(&self, request: VaultRequestFrame) -> ExchangeFuture {
        let guard = InFlight::start(&self.counters);
        let parsed: Value = serde_json::from_slice(request.payload()).unwrap_or(Value::Null);
        let mut reply = (self.respond)(&parsed);
        let id = request.id().to_owned();
        Box::pin(async move {
            loop {
                match reply {
                    FakeReply::After(delay, inner) => {
                        tokio::time::sleep(delay).await;
                        reply = *inner;
                    }
                    FakeReply::Hang => std::future::pending::<()>().await,
                    FakeReply::Fail(err) => return guard.settle(Err(err)),
                    FakeReply::Raw(bytes) => return guard.settle(Ok(bytes)),
                    FakeReply::Json(mut value) => {
                        if let Value::Object(map) = &mut value {
                            map.entry("id").or_insert_with(|| Value::String(id.clone()));
                        }
                        let bytes = serde_json::to_vec(&value).unwrap_or_default();
                        return guard.settle(Ok(bytes));
                    }
                }
            }
        })
    }
}
