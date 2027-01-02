//! Takes over, once, the snapshot that an earlier release kept in NATS.
//!
//! Until this has ended, nobody knows what the operator pinned, so every read and change of the snapshot is refused. It ends
//! with the snapshot, or with the broker's word that there is none, and never because the broker did not answer or the
//! snapshot is unreadable. After that the Hub never reads the bucket again. The bucket stays for an earlier release.
//!
//! The Hub tries in the background from its start, whatever the switch and the setup say. A request that needs the snapshot
//! before that tries once itself, for a short time. NATS is asked outside every transaction and every lock of the collector.

use std::{
    error::Error as _,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use async_nats::{
    connection::State,
    jetstream::{
        self, ErrorCode,
        context::{GetStreamError, GetStreamErrorKind, KeyValueError},
    },
};
use axum::body::Bytes;
use laravel::{container::Inject, context::Context};
use laravel_core::context::Internals as _;
use orbit_extension::{Host, HostResult};
use orbit_hub_core::{AppState, presence};
use tokio::sync::Mutex;

use crate::{
    runtime::Collector,
    snapshot::{decode, unavailable},
    store::{self, Held},
};

const BUCKET: &str = "orbit_ai_router_snapshot";
const KEY: &str = "snapshot";

/// How long a request waits for the broker.
const REQUEST_LIMIT: Duration = Duration::from_secs(2);
/// How long one attempt in the background waits for it.
const ATTEMPT_LIMIT: Duration = Duration::from_secs(10);

/// What is stored, once the takeover has ended.
pub(crate) async fn held(host: &dyn Host) -> HostResult<Held> {
    if let Some(held) = store::load(host).await? {
        return Ok(held);
    }
    attempt(host, REQUEST_LIMIT).await?;
    store::load(host).await?.ok_or_else(unavailable)
}

/// Refuses until the takeover has ended, without a look at what is stored.
pub(crate) async fn ensure(host: &dyn Host) -> HostResult<()> {
    if store::taken_over(host).await? {
        return Ok(());
    }
    attempt(host, REQUEST_LIMIT).await
}

/// What this process knows of its takeover.
#[derive(Debug, Default)]
pub(crate) struct Progress {
    /// Held while the takeover runs in the background.
    pub(crate) running: Arc<Mutex<()>>,
    /// Spares the background a look at the database before each try: a broker can be away for long.
    ended: AtomicBool,
}

impl Progress {
    pub(crate) fn end(&self) {
        self.ended.store(true, Ordering::Release);
    }
}

/// Starts the takeover in the background, unless it has ended or is running.
pub(crate) async fn start(
    host: &Inject<dyn Host>,
    collector: &Inject<Collector>,
) -> HostResult<()> {
    let mut look = store::taken_over(&**host).await;
    if matches!(look, Ok(true)) {
        collector.takeover.end();
        return Ok(());
    }
    let Ok(running) = Arc::clone(&collector.takeover.running).try_lock_owned() else {
        return Ok(());
    };
    let state = laravel::resolve::<AppState>()
        .await
        .map_err(|_| unavailable())?;
    let mut connection = state.nats_connection.subscribe();
    let shutting_down = Context::current().ok_or_else(unavailable)?.shutdown();
    let (host, collector) = (host.clone(), collector.clone());
    let work = async move {
        let _running = running;
        let mut tries = 0;
        // A marker that could not be read may be there, and then the bucket must not be read again.
        let ended = loop {
            if let Ok(ended) = look {
                break ended;
            }
            if !presence::wait_retry(presence::retry_delay(tries), &mut connection).await {
                return;
            }
            tries += 1;
            look = store::taken_over(&*host).await;
        };
        if ended {
            collector.takeover.end();
        }
        tries = 0;
        // A request can have ended it while this waited.
        while !collector.takeover.ended.load(Ordering::Acquire)
            && let Err(error) = attempt(&*host, ATTEMPT_LIMIT).await
        {
            tracing::warn!(
                code = error.code,
                "the AI Router snapshot in NATS is not taken over yet"
            );
            if !presence::wait_retry(presence::retry_delay(tries), &mut connection).await {
                return;
            }
            tries += 1;
        }
        // A request can have ended the takeover and left before it told the collector.
        collector.taken_over(&*host).await;
    };
    laravel::task::background(async move {
        tokio::select! {
            biased;
            () = shutting_down => (),
            () = work => (),
        }
        Ok(())
    })
    .map_err(|_| unavailable())
}

/// Asks the broker, and uses the database only once that has answered. The caller knows of no takeover that has ended.
async fn attempt(host: &dyn Host, limit: Duration) -> HostResult<()> {
    let nats = host.nats().map_err(|_| unavailable())?;
    // Only the wait for the broker is cut short, never the commit.
    let found = tokio::time::timeout(limit, fetch(nats))
        .await
        .map_err(|_| unavailable())??;
    if settle(host, found.as_deref()).await? {
        let collector = laravel::resolve::<Collector>()
            .await
            .map_err(|_| unavailable())?;
        collector.taken_over(host).await;
    }
    Ok(())
}

/// Ends the takeover with what the broker answered. False if it had ended already.
pub(crate) async fn settle(host: &dyn Host, found: Option<&[u8]>) -> HostResult<bool> {
    let mut snapshot = found.map(decode).transpose()?;
    if let Some(snapshot) = &mut snapshot {
        // Saved before the catalog had revisions. Conn refuses revision 0.
        let revision = snapshot.catalog.revision();
        snapshot.catalog.number(Some(revision), 0)?;
    }
    store::take_over(host, snapshot.as_ref()).await
}

/// The snapshot in NATS. None when the broker says that it has no such bucket or key.
async fn fetch(nats: async_nats::Client) -> HostResult<Option<Bytes>> {
    // Without a connection the client would hold the request back until it times out.
    if nats.connection_state() != State::Connected {
        return Err(unavailable());
    }
    let bucket = match jetstream::new(nats).get_key_value(BUCKET).await {
        Ok(bucket) => bucket,
        Err(error) if bucket_missing(&error) => return Ok(None),
        Err(_) => return Err(unavailable()),
    };
    bucket.get(KEY).await.map_err(|_| unavailable())
}

fn bucket_missing(error: &KeyValueError) -> bool {
    error
        .source()
        .and_then(|source| source.downcast_ref::<GetStreamError>())
        .is_some_and(|source| {
            matches!(source.kind(), GetStreamErrorKind::JetStream(err) if err.error_code() == ErrorCode::STREAM_NOT_FOUND)
        })
}
