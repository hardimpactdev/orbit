use std::{future::Future, sync::Arc, time::Duration};

use async_nats::jetstream;
use laravel::{context::Context, crypt::Encrypted};
use laravel_core::context::Internals as _;
use orbit_extension::{Host, HostResult, Refusal, Secret};
use tokio::{
    sync::{Mutex, Notify, oneshot},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

use crate::{
    SLUG,
    collector::{Config, Management},
    snapshot::{BUCKET, KEY, Snapshot},
};

// CodexBar rejects snapshots after three minutes. Leave room for collection.
const REFRESH_INTERVAL: Duration = Duration::from_secs(120);

/// One worker per Gateway application.
#[derive(Default)]
pub(crate) struct Collector {
    worker: Mutex<Option<Worker>>,
    refresh: Arc<Notify>,
}

impl Collector {
    pub(crate) async fn reconcile(&self, host: &dyn Host) -> HostResult<()> {
        let mut worker = self.worker.lock().await;
        // Re-read under the worker lock so overlapping switches and setup calls converge on
        // the latest committed state even if their post-commit hooks run out of order.
        if !host.extension_enabled(SLUG).await? {
            stop(&mut worker).await;
            return Ok(());
        }
        let Some(config) = load_config(host).await? else {
            stop(&mut worker).await;
            return Ok(());
        };
        if !worker.as_mut().is_some_and(|worker| {
            *worker.config == config
                && matches!(
                    worker.finished.try_recv(),
                    Err(oneshot::error::TryRecvError::Empty)
                )
        }) {
            stop(&mut worker).await;
            *worker = Some(Worker::start(
                config,
                jetstream::new(host.nats()?),
                Arc::clone(&self.refresh),
            )?);
        }
        self.request_refresh();
        Ok(())
    }

    /// Requests a refresh after a caller has changed an account in `CLIProxyAPI`.
    pub(crate) fn request_refresh(&self) {
        self.refresh.notify_one();
    }

    pub(crate) async fn while_stopped<T>(&self, work: impl Future<Output = T>) -> T {
        let mut worker = self.worker.lock().await;
        stop(&mut worker).await;
        work.await
    }
}

pub(crate) async fn load_config(host: &dyn Host) -> HostResult<Option<Config>> {
    let row = host
        .database()?
        .query("SELECT router_url, management_key FROM ai_router_setups WHERE id = 1")
        .select_one()
        .await
        .map_err(crate::lifecycle::database_error)?;
    row.map(|row| {
        let url = row.try_get(0).map_err(crate::lifecycle::database_error)?;
        let key: Encrypted<String> = row.try_get(1).map_err(crate::lifecycle::database_error)?;
        Ok(Config {
            url,
            management_key: Secret::new(key.into_inner()),
        })
    })
    .transpose()
}

struct Worker {
    config: Arc<Config>,
    cancel: CancellationToken,
    finished: oneshot::Receiver<()>,
}

impl Worker {
    fn start(config: Config, js: jetstream::Context, refresh: Arc<Notify>) -> HostResult<Self> {
        let config = Arc::new(config);
        let cancel = CancellationToken::new();
        let (done, finished) = oneshot::channel();
        let stopping = Context::current()
            .ok_or_else(runtime_unavailable)?
            .shutdown();
        let task = collect(Arc::clone(&config), js, refresh, cancel.clone(), stopping);
        laravel::task::background(async move {
            task.await;
            let _ = done.send(());
            Ok(())
        })
        .map_err(|_| runtime_unavailable())?;
        Ok(Self {
            config,
            cancel,
            finished,
        })
    }
}

fn runtime_unavailable() -> Refusal {
    Refusal::new(
        503,
        "ai_router.collector_unavailable",
        "The AI Router collector could not start.",
    )
}

async fn stop(worker: &mut Option<Worker>) {
    if let Some(worker) = worker.as_mut()
        && !worker.finished.is_terminated()
    {
        worker.cancel.cancel();
        let _ = (&mut worker.finished).await;
    }
    *worker = None;
}

async fn collect(
    config: Arc<Config>,
    js: jetstream::Context,
    refresh: Arc<Notify>,
    cancel: CancellationToken,
    shutting_down: impl Future<Output = ()>,
) {
    let management = match Management::new(&config) {
        Ok(management) => management,
        Err(error) => {
            tracing::warn!(?error, "AI Router HTTP client could not start");
            return;
        }
    };
    let stopped = async {
        tokio::select! {
            () = cancel.cancelled() => (),
            () = shutting_down => (),
        }
    };
    tokio::pin!(stopped);

    let mut interval =
        tokio::time::interval_at(Instant::now() + REFRESH_INTERVAL, REFRESH_INTERVAL);
    loop {
        tokio::select! {
            biased;
            () = &mut stopped => return,
            () = refresh.notified() => (),
            _ = interval.tick() => (),
        }
        let result = loop {
            tokio::select! {
                biased;
                () = &mut stopped => return,
                // A setup or account change can make the in-flight response stale.
                () = refresh.notified() => (),
                result = management.collect() => break result,
            }
        };
        match result {
            Ok(snapshot) => {
                // Let an admitted KV write settle before disable or destroy returns.
                if publish(&js, &snapshot).await.is_err() {
                    tracing::warn!("AI Router snapshot could not be published");
                }
            }
            Err(error) => tracing::warn!(?error, "AI Router collection failed"),
        }
        interval.reset();
    }
}

async fn publish(js: &jetstream::Context, snapshot: &Snapshot) -> Result<(), ()> {
    let bucket = js.get_key_value(BUCKET).await.map_err(|_| ())?;
    let payload = serde_json::to_vec(snapshot).map_err(|_| ())?;
    bucket.put(KEY, payload.into()).await.map_err(|_| ())?;
    Ok(())
}
